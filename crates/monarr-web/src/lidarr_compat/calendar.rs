use super::{
    parse_bool_exact, parse_positive_i32_exact, reject_detail_query, reject_duplicate_param,
    take_snapshot_array,
};
use crate::{json_err, monarr_err_response, WebAppState};
use axum::extract::{OriginalUri, Path as AxumPath, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::{DateTime, Duration, NaiveDate, Utc};
use serde_json::Value;
use std::collections::HashMap;

fn parse_calendar_bound(raw: &str, label: &str, is_end: bool) -> Result<DateTime<Utc>, Response> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            format!("invalid {label}: expected RFC3339 date-time or YYYY-MM-DD"),
        ));
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        return Ok(dt.with_timezone(&Utc));
    }
    if trimmed.len() == 10 && trimmed.as_bytes()[4] == b'-' && trimmed.as_bytes()[7] == b'-' {
        if let Ok(date) = NaiveDate::parse_from_str(trimmed, "%Y-%m-%d") {
            let target_date = if is_end { date.succ_opt() } else { Some(date) };
            if let Some(ndt) = target_date.and_then(|d| d.and_hms_opt(0, 0, 0)) {
                return Ok(DateTime::<Utc>::from_naive_utc_and_offset(ndt, Utc));
            }
        }
    }
    Err(json_err(
        StatusCode::BAD_REQUEST,
        format!("invalid {label}: expected RFC3339 date-time or YYYY-MM-DD"),
    ))
}

struct CalendarParams {
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    unmonitored: bool,
    include_artist: bool,
}

fn parse_calendar_params(query: &str) -> Result<CalendarParams, Response> {
    let mut start: Option<DateTime<Utc>> = None;
    let mut end: Option<DateTime<Utc>> = None;
    let mut unmonitored: Option<bool> = None;
    let mut include_artist: Option<bool> = None;

    for (k, v) in url::form_urlencoded::parse(query.as_bytes()) {
        match k.as_ref() {
            "start" => {
                reject_duplicate_param(&start, "start")?;
                start = Some(parse_calendar_bound(&v, "start", false)?);
            }
            "end" => {
                reject_duplicate_param(&end, "end")?;
                end = Some(parse_calendar_bound(&v, "end", true)?);
            }
            "unmonitored" => {
                reject_duplicate_param(&unmonitored, "unmonitored")?;
                unmonitored = Some(parse_bool_exact(&v, "unmonitored")?);
            }
            "includeArtist" => {
                reject_duplicate_param(&include_artist, "includeArtist")?;
                include_artist = Some(parse_bool_exact(&v, "includeArtist")?);
            }
            "tags" => {
                return Err(json_err(
                    StatusCode::BAD_REQUEST,
                    "unsupported query parameter 'tags': tags are unavailable in music catalog snapshot",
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

    if let (Some(s), Some(e)) = (start, end) {
        if s > e {
            return Err(json_err(
                StatusCode::BAD_REQUEST,
                "invalid calendar range: 'start' must not be after 'end'",
            ));
        }
    }

    let now = Utc::now();
    Ok(CalendarParams {
        start: start.unwrap_or_else(|| now - Duration::days(1)),
        end: end.unwrap_or_else(|| now + Duration::days(14)),
        unmonitored: unmonitored.unwrap_or(false),
        include_artist: include_artist.unwrap_or(false),
    })
}

pub(super) async fn list(State(st): State<WebAppState>, uri: OriginalUri) -> Response {
    let params = match parse_calendar_params(uri.0.query().unwrap_or_default()) {
        Ok(p) => p,
        Err(resp) => return resp,
    };

    let mut snapshot = match st.control.music_catalog_snapshot(None).await {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };
    let artists = match take_snapshot_array(&mut snapshot, "artists") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let albums = match take_snapshot_array(&mut snapshot, "albums") {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    let artists_by_id: HashMap<u64, Value> = artists
        .into_iter()
        .filter_map(|a| Some((a.get("id").and_then(Value::as_u64)?, a)))
        .collect();

    let mut matched: Vec<(DateTime<Utc>, u64, Value)> = Vec::new();
    for mut album in albums {
        if !params.unmonitored && album.get("monitored").and_then(Value::as_bool) != Some(true) {
            continue;
        }
        let Some(release_dt) = album
            .get("releaseDate")
            .and_then(Value::as_str)
            .and_then(|s| DateTime::parse_from_rfc3339(s.trim()).ok())
            .map(|dt| dt.with_timezone(&Utc))
        else {
            continue;
        };
        if release_dt < params.start || release_dt >= params.end {
            continue;
        }

        let artist = album
            .get("artistId")
            .and_then(Value::as_u64)
            .and_then(|aid| artists_by_id.get(&aid));
        if !params.unmonitored
            && artist.and_then(|a| a.get("monitored").and_then(Value::as_bool)) != Some(true)
        {
            continue;
        }
        if params.include_artist {
            if let (Some(artist_val), Some(obj)) = (artist, album.as_object_mut()) {
                obj.insert("artist".to_string(), artist_val.clone());
            }
        }

        let id = album.get("id").and_then(Value::as_u64).unwrap_or(0);
        matched.push((release_dt, id, album));
    }

    matched.sort_by_key(|(dt, id, _)| (*dt, *id));
    let out: Vec<Value> = matched.into_iter().map(|(_, _, album)| album).collect();
    Json(out).into_response()
}

pub(super) async fn detail(
    State(st): State<WebAppState>,
    AxumPath(raw_id): AxumPath<String>,
    uri: OriginalUri,
) -> Response {
    if let Err(resp) = reject_detail_query(&uri) {
        return resp;
    }
    let id = match parse_positive_i32_exact(&raw_id, "id") {
        Ok(id) => id,
        Err(resp) => return resp,
    };

    let mut snapshot = match st.control.music_catalog_snapshot(None).await {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };
    let albums = match take_snapshot_array(&mut snapshot, "albums") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    match albums
        .into_iter()
        .find(|a| a.get("id").and_then(Value::as_u64) == Some(id))
    {
        Some(album) => Json(album).into_response(),
        None => json_err(StatusCode::NOT_FOUND, format!("album {id} not found")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use axum::http::Uri;
    use monarr_core::config::WebConfig;
    use monarr_core::{EventBus, ModuleDescriptor, ModuleId, Result};
    use monarr_kernel::ControlPlane;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    struct MockCalendarControl {
        snapshot_calls: AtomicUsize,
    }

    impl MockCalendarControl {
        fn new() -> Self {
            Self {
                snapshot_calls: AtomicUsize::new(0),
            }
        }
    }

    #[async_trait]
    impl ControlPlane for MockCalendarControl {
        async fn status_json(&self) -> Result<Value> {
            Ok(json!({}))
        }
        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            Vec::new()
        }
        async fn toggle_module(&self, id: ModuleId, _enabled: bool) -> Result<ModuleDescriptor> {
            Err(monarr_core::MonarrError::ModuleNotCompiled(id))
        }
        async fn get_redacted_config(&self) -> Result<Value> {
            Ok(json!({}))
        }
        async fn patch_config(&self, _patch: Value) -> Result<Value> {
            Ok(json!({}))
        }
        async fn music_catalog_snapshot(&self, _artist_id: Option<u64>) -> Result<Value> {
            self.snapshot_calls.fetch_add(1, Ordering::SeqCst);
            Ok(json!({
                "artists": [
                    { "id": 10, "artistName": "Monitored Artist", "monitored": true },
                    { "id": 20, "artistName": "Unmonitored Artist", "monitored": false },
                ],
                "albums": [
                    {
                        "id": 102,
                        "title": "Start Boundary",
                        "artistId": 10,
                        "monitored": true,
                        "releaseDate": "2026-06-10T00:00:00Z"
                    },
                    {
                        "id": 101,
                        "title": "Same Date Lower ID",
                        "artistId": 10,
                        "monitored": true,
                        "releaseDate": "2026-06-10T00:00:00Z"
                    },
                    {
                        "id": 103,
                        "title": "Mid Window",
                        "artistId": 10,
                        "monitored": true,
                        "releaseDate": "2026-06-12T15:30:00+02:00"
                    },
                    {
                        "id": 104,
                        "title": "End Boundary Excluded",
                        "artistId": 10,
                        "monitored": true,
                        "releaseDate": "2026-06-15T00:00:00Z"
                    },
                    {
                        "id": 105,
                        "title": "Unmonitored Album",
                        "artistId": 10,
                        "monitored": false,
                        "releaseDate": "2026-06-11T00:00:00Z"
                    },
                    {
                        "id": 106,
                        "title": "Unmonitored Artist Album",
                        "artistId": 20,
                        "monitored": true,
                        "releaseDate": "2026-06-11T00:00:00Z"
                    },
                    {
                        "id": 107,
                        "title": "Missing Release Date",
                        "artistId": 10,
                        "monitored": true
                    }
                ],
                "tracks": [],
                "trackFiles": [],
            }))
        }
    }

    fn test_state(ctrl: Arc<MockCalendarControl>) -> WebAppState {
        WebAppState {
            cfg: WebConfig::default(),
            control: ctrl,
            mcp: None,
            events: EventBus::default(),
        }
    }

    async fn body_json(resp: Response) -> Value {
        let bytes = axum::body::to_bytes(resp.into_body(), 256 * 1024)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn calendar_list_rejects_invalid_duplicate_tags_and_bounds_before_snapshot() {
        let ctrl = Arc::new(MockCalendarControl::new());
        let st = test_state(Arc::clone(&ctrl));

        for query in [
            "unknown=1",
            "start=2026-06-10&start=2026-06-11",
            "end=2026-06-10&end=2026-06-11",
            "unmonitored=true&unmonitored=false",
            "includeArtist=true&includeArtist=false",
            "unmonitored=yes",
            "includeArtist=1",
            "start=not-a-date",
            "end=2026-6-1",
            "start=2026-06-15&end=2026-06-10",
            "tags=1",
            "tags=",
        ] {
            let uri = OriginalUri(
                format!("/lidarr/api/v1/calendar?{query}")
                    .parse::<Uri>()
                    .unwrap(),
            );
            let resp = list(State(st.clone()), uri).await;
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "query={query}");
        }
        assert_eq!(ctrl.snapshot_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn calendar_list_errors_do_not_echo_caller_values() {
        let ctrl = Arc::new(MockCalendarControl::new());
        let st = test_state(Arc::clone(&ctrl));

        for (query, secret) in [
            ("secretParam=1", "secretParam"),
            ("start=secret-bad-start", "secret-bad-start"),
            ("end=secret-bad-end", "secret-bad-end"),
        ] {
            let uri = OriginalUri(
                format!("/lidarr/api/v1/calendar?{query}")
                    .parse::<Uri>()
                    .unwrap(),
            );
            let resp = list(State(st.clone()), uri).await;
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "query={query}");
            let bytes = axum::body::to_bytes(resp.into_body(), 64 * 1024)
                .await
                .unwrap();
            let body = String::from_utf8_lossy(&bytes);
            assert!(
                !body.contains(secret),
                "error response for '{query}' should not echo '{secret}': {body}"
            );
        }
        assert_eq!(ctrl.snapshot_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn calendar_list_filters_half_open_utc_monitored_artist_and_sorts_by_date_then_id() {
        let ctrl = Arc::new(MockCalendarControl::new());
        let st = test_state(Arc::clone(&ctrl));

        let uri = OriginalUri(
            "/lidarr/api/v1/calendar?start=2026-06-10T00:00:00Z&end=2026-06-15T00:00:00Z"
                .parse::<Uri>()
                .unwrap(),
        );
        let resp = list(State(st.clone()), uri).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let arr = body_json(resp).await;
        let ids: Vec<u64> = arr
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a["id"].as_u64().unwrap())
            .collect();
        assert_eq!(ids, vec![101, 102, 103]);
        assert!(arr[0].get("artist").is_none());

        // Date-only end includes that entire UTC day via [start, end + 1d), and includeArtist/unmonitored work.
        let uri_full = OriginalUri(
            "/lidarr/api/v1/calendar?start=2026-06-10&end=2026-06-15&unmonitored=true&includeArtist=true"
                .parse::<Uri>()
                .unwrap(),
        );
        let resp_full = list(State(st), uri_full).await;
        assert_eq!(resp_full.status(), StatusCode::OK);
        let arr_full = body_json(resp_full).await;
        let ids_full: Vec<u64> = arr_full
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a["id"].as_u64().unwrap())
            .collect();
        assert_eq!(ids_full, vec![101, 102, 105, 106, 103, 104]);
        assert_eq!(arr_full[0]["artist"]["id"], 10);
        assert_eq!(arr_full[3]["artist"]["id"], 20);
    }

    #[tokio::test]
    async fn calendar_detail_returns_album_or_rejects_invalid_and_missing() {
        let ctrl = Arc::new(MockCalendarControl::new());
        let st = test_state(Arc::clone(&ctrl));

        let bad_query = OriginalUri(
            "/lidarr/api/v1/calendar/101?includeArtist=true"
                .parse::<Uri>()
                .unwrap(),
        );
        assert_eq!(
            detail(State(st.clone()), AxumPath("101".into()), bad_query)
                .await
                .status(),
            StatusCode::BAD_REQUEST
        );

        let bad_id = OriginalUri("/lidarr/api/v1/calendar/0".parse::<Uri>().unwrap());
        assert_eq!(
            detail(State(st.clone()), AxumPath("0".into()), bad_id)
                .await
                .status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(ctrl.snapshot_calls.load(Ordering::SeqCst), 0);

        let missing = OriginalUri("/lidarr/api/v1/calendar/999".parse::<Uri>().unwrap());
        assert_eq!(
            detail(State(st.clone()), AxumPath("999".into()), missing)
                .await
                .status(),
            StatusCode::NOT_FOUND
        );

        let ok = OriginalUri("/lidarr/api/v1/calendar/101".parse::<Uri>().unwrap());
        let resp = detail(State(st), AxumPath("101".into()), ok).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let album = body_json(resp).await;
        assert_eq!(album["id"], 101);
        assert_eq!(album["title"], "Same Date Lower ID");
    }
}
