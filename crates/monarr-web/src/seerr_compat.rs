//! Overseerr / Jellyseerr v1 compatibility shim mounted at `/seerr/api/v1/...`.
//!
//! Provides fail-closed `X-Api-Key` / `Bearer` authenticated endpoints consumed by
//! external Seerr clients (such as `living-room-gateway`) over Monarr's unified
//! TMDB discovery, catalog/Plex availability, and `RequestsEngine` state.

use crate::{check_auth, json_err, monarr_err_response, WebAppState};
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use monarr_core::config::WebConfig;
use monarr_core::SecretString;
use serde::Deserialize;
use serde_json::{json, Map, Value};

#[derive(Debug, Default, Deserialize)]
pub struct DiscoverPageQuery {
    pub page: Option<u64>,
    pub query: Option<String>,
    pub q: Option<String>,
    pub language: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct CompatRequestListQuery {
    pub take: Option<usize>,
    pub skip: Option<usize>,
    pub sort: Option<String>,
    pub filter: Option<String>,
}

fn has_non_empty_secret(opt: &Option<SecretString>) -> Option<&SecretString> {
    opt.as_ref()
        .filter(|s| !s.expose_secret().trim().is_empty())
}

fn secret_matches_header_or_query(
    headers: &HeaderMap,
    query_apikey: Option<&str>,
    expected: &SecretString,
) -> bool {
    if let Some(hdr_key) = headers.get("x-api-key").and_then(|v| v.to_str().ok()) {
        if SecretString::new(hdr_key.trim().to_string()) == *expected {
            return true;
        }
    }
    if let Some(q_key) = query_apikey {
        if SecretString::new(q_key.trim().to_string()) == *expected {
            return true;
        }
    }
    if let Some(auth) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    {
        if let Some(tok) = auth.strip_prefix("Bearer ") {
            if SecretString::new(tok.trim().to_string()) == *expected {
                return true;
            }
        }
    }
    false
}

/// Fail-closed authentication for `/seerr/api/v1/*`.
///
/// Enforces constant-time `SecretString` matching against `web.seerr_compat_api_key`
/// (if non-empty) or `web.auth_token` (if non-empty), without LAN bypass.
pub fn check_seerr_auth(cfg: &WebConfig, headers: &HeaderMap, query_apikey: Option<&str>) -> bool {
    if let Some(expected) = has_non_empty_secret(&cfg.seerr_compat_api_key) {
        return secret_matches_header_or_query(headers, query_apikey, expected);
    }
    if let Some(expected) = has_non_empty_secret(&cfg.auth_token) {
        return secret_matches_header_or_query(headers, query_apikey, expected);
    }
    check_auth(cfg, headers)
}

pub fn unauth_response() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({ "message": "Unauthorized" })),
    )
        .into_response()
}

pub fn router() -> Router<WebAppState> {
    Router::new()
        .route("/api/v1/status", get(seerr_status))
        .route("/api/v1/search", get(seerr_search))
        .route("/api/v1/discover/trending", get(seerr_discover_trending))
        .route("/api/v1/discover/movies", get(seerr_discover_movies))
        .route(
            "/api/v1/discover/movies/upcoming",
            get(seerr_discover_movies_upcoming),
        )
        .route(
            "/api/v1/discover/movies/genre/{gid}",
            get(seerr_discover_movie_genre),
        )
        .route("/api/v1/discover/tv", get(seerr_discover_tv))
        .route(
            "/api/v1/discover/tv/upcoming",
            get(seerr_discover_tv_upcoming),
        )
        .route(
            "/api/v1/discover/tv/genre/{gid}",
            get(seerr_discover_tv_genre),
        )
        .route("/api/v1/genres/{media_type}", get(seerr_genres))
        .route("/api/v1/movie/{id}", get(seerr_movie_detail))
        .route(
            "/api/v1/movie/{id}/recommendations",
            get(seerr_movie_recommendations),
        )
        .route("/api/v1/movie/{id}/similar", get(seerr_movie_similar))
        .route("/api/v1/tv/{id}", get(seerr_tv_detail))
        .route(
            "/api/v1/tv/{id}/recommendations",
            get(seerr_tv_recommendations),
        )
        .route("/api/v1/tv/{id}/similar", get(seerr_tv_similar))
        .route(
            "/api/v1/request",
            get(seerr_requests_list).post(seerr_request_submit),
        )
}

async fn seerr_status() -> Response {
    Json(json!({
        "version": "0.1.0-monarr",
        "commitTag": env!("CARGO_PKG_VERSION"),
        "updateAvailable": false,
        "commitsBehind": 0,
        "restartRequired": false,
    }))
    .into_response()
}

async fn run_discover_list(
    st: &WebAppState,
    payload: Value,
    default_media_type: Option<&str>,
    fallback_page: u64,
) -> Response {
    match st
        .control
        .submit_request(json!({ "__discover": payload }))
        .await
    {
        Ok(v) => Json(normalize_discover_page(
            v,
            default_media_type,
            fallback_page,
        ))
        .into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn seerr_search(
    State(st): State<WebAppState>,
    Query(q): Query<DiscoverPageQuery>,
) -> Response {
    let page = q.page.unwrap_or(1).clamp(1, 50);
    let query_str = q
        .query
        .as_deref()
        .or(q.q.as_deref())
        .map(str::trim)
        .unwrap_or("");
    if query_str.is_empty() {
        return Json(json!({
            "page": page,
            "totalPages": 1,
            "totalResults": 0,
            "results": [],
        }))
        .into_response();
    }
    run_discover_list(
        &st,
        json!({
            "mode": "search_multi",
            "query": query_str,
            "page": page,
        }),
        None,
        page,
    )
    .await
}

async fn seerr_discover_trending(
    State(st): State<WebAppState>,
    Query(q): Query<DiscoverPageQuery>,
) -> Response {
    let page = q.page.unwrap_or(1).clamp(1, 50);
    run_discover_list(
        &st,
        json!({
            "mode": "trending_all",
            "page": page,
        }),
        None,
        page,
    )
    .await
}

async fn seerr_discover_movies(
    State(st): State<WebAppState>,
    Query(q): Query<DiscoverPageQuery>,
) -> Response {
    let page = q.page.unwrap_or(1).clamp(1, 50);
    run_discover_list(
        &st,
        json!({
            "mode": "discover",
            "kind": "movie",
            "page": page,
        }),
        Some("movie"),
        page,
    )
    .await
}

async fn seerr_discover_movies_upcoming(
    State(st): State<WebAppState>,
    Query(q): Query<DiscoverPageQuery>,
) -> Response {
    let page = q.page.unwrap_or(1).clamp(1, 50);
    run_discover_list(
        &st,
        json!({
            "mode": "upcoming_movies",
            "kind": "movie",
            "page": page,
        }),
        Some("movie"),
        page,
    )
    .await
}

fn parse_positive_u64(raw: &str, label: &str) -> std::result::Result<u64, Response> {
    raw.trim()
        .parse::<u64>()
        .ok()
        .filter(|&n| n > 0)
        .ok_or_else(|| json_err(StatusCode::BAD_REQUEST, format!("invalid {label} '{raw}'")))
}

async fn seerr_discover_movie_genre(
    State(st): State<WebAppState>,
    AxumPath(gid): AxumPath<String>,
    Query(q): Query<DiscoverPageQuery>,
) -> Response {
    let genre_id = match parse_positive_u64(&gid, "genre id") {
        Ok(id) => id,
        Err(r) => return r,
    };
    let page = q.page.unwrap_or(1).clamp(1, 50);
    run_discover_list(
        &st,
        json!({
            "mode": "discover",
            "kind": "movie",
            "genre": genre_id.to_string(),
            "page": page,
        }),
        Some("movie"),
        page,
    )
    .await
}

async fn seerr_discover_tv(
    State(st): State<WebAppState>,
    Query(q): Query<DiscoverPageQuery>,
) -> Response {
    let page = q.page.unwrap_or(1).clamp(1, 50);
    run_discover_list(
        &st,
        json!({
            "mode": "discover",
            "kind": "tv",
            "page": page,
        }),
        Some("tv"),
        page,
    )
    .await
}

async fn seerr_discover_tv_upcoming(
    State(st): State<WebAppState>,
    Query(q): Query<DiscoverPageQuery>,
) -> Response {
    let page = q.page.unwrap_or(1).clamp(1, 50);
    run_discover_list(
        &st,
        json!({
            "mode": "upcoming_tv",
            "kind": "tv",
            "page": page,
        }),
        Some("tv"),
        page,
    )
    .await
}

async fn seerr_discover_tv_genre(
    State(st): State<WebAppState>,
    AxumPath(gid): AxumPath<String>,
    Query(q): Query<DiscoverPageQuery>,
) -> Response {
    let genre_id = match parse_positive_u64(&gid, "genre id") {
        Ok(id) => id,
        Err(r) => return r,
    };
    let page = q.page.unwrap_or(1).clamp(1, 50);
    run_discover_list(
        &st,
        json!({
            "mode": "discover",
            "kind": "tv",
            "genre": genre_id.to_string(),
            "page": page,
        }),
        Some("tv"),
        page,
    )
    .await
}

async fn seerr_genres(
    State(st): State<WebAppState>,
    AxumPath(media_type): AxumPath<String>,
) -> Response {
    let mt = media_type.trim().to_ascii_lowercase();
    if mt != "movie" && mt != "tv" {
        return json_err(
            StatusCode::BAD_REQUEST,
            format!("invalid media_type '{media_type}'; expected 'movie' or 'tv'"),
        );
    }
    match st
        .control
        .submit_request(json!({
            "__discover": {
                "mode": "genres",
                "kind": mt,
            }
        }))
        .await
    {
        Ok(v) => {
            let list = v
                .get("genres")
                .and_then(Value::as_array)
                .cloned()
                .or_else(|| v.as_array().cloned())
                .unwrap_or_default();
            Json(Value::Array(list)).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

async fn run_detail(st: &WebAppState, kind: &str, raw_id: &str) -> Response {
    let tmdb_id = match parse_positive_u64(raw_id, "tmdb_id") {
        Ok(id) => id,
        Err(r) => return r,
    };
    match st
        .control
        .submit_request(json!({
            "__discover": {
                "mode": "detail",
                "kind": kind,
                "tmdb_id": tmdb_id,
            }
        }))
        .await
    {
        Ok(v) => Json(normalize_tmdb_item_to_seerr(v, Some(kind))).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

async fn run_related(
    st: &WebAppState,
    kind: &str,
    raw_id: &str,
    mode: &str,
    page: u64,
) -> Response {
    let tmdb_id = match parse_positive_u64(raw_id, "tmdb_id") {
        Ok(id) => id,
        Err(r) => return r,
    };
    run_discover_list(
        st,
        json!({
            "mode": mode,
            "kind": kind,
            "tmdb_id": tmdb_id,
            "page": page,
        }),
        Some(kind),
        page,
    )
    .await
}

async fn seerr_movie_detail(
    State(st): State<WebAppState>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    run_detail(&st, "movie", &id).await
}

async fn seerr_movie_recommendations(
    State(st): State<WebAppState>,
    AxumPath(id): AxumPath<String>,
    Query(q): Query<DiscoverPageQuery>,
) -> Response {
    run_related(
        &st,
        "movie",
        &id,
        "recommendations",
        q.page.unwrap_or(1).clamp(1, 50),
    )
    .await
}

async fn seerr_movie_similar(
    State(st): State<WebAppState>,
    AxumPath(id): AxumPath<String>,
    Query(q): Query<DiscoverPageQuery>,
) -> Response {
    run_related(
        &st,
        "movie",
        &id,
        "similar",
        q.page.unwrap_or(1).clamp(1, 50),
    )
    .await
}

async fn seerr_tv_detail(
    State(st): State<WebAppState>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    run_detail(&st, "tv", &id).await
}

async fn seerr_tv_recommendations(
    State(st): State<WebAppState>,
    AxumPath(id): AxumPath<String>,
    Query(q): Query<DiscoverPageQuery>,
) -> Response {
    run_related(
        &st,
        "tv",
        &id,
        "recommendations",
        q.page.unwrap_or(1).clamp(1, 50),
    )
    .await
}

async fn seerr_tv_similar(
    State(st): State<WebAppState>,
    AxumPath(id): AxumPath<String>,
    Query(q): Query<DiscoverPageQuery>,
) -> Response {
    run_related(&st, "tv", &id, "similar", q.page.unwrap_or(1).clamp(1, 50)).await
}

async fn seerr_requests_list(
    State(st): State<WebAppState>,
    Query(q): Query<CompatRequestListQuery>,
) -> Response {
    let take = q.take.unwrap_or(20).clamp(1, 50);
    let skip = q.skip.unwrap_or(0);
    let filter = q
        .filter
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "all".to_string());
    if !matches!(
        filter.as_str(),
        "all" | "pending" | "approved" | "processing" | "available" | "unavailable" | "failed"
    ) {
        return json_err(
            StatusCode::BAD_REQUEST,
            format!("invalid requests filter '{filter}'"),
        );
    }

    let raw = match st.control.list_requests().await {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };
    let mut rows: Vec<Value> = match raw {
        Value::Array(arr) => arr,
        other => other
            .get("requests")
            .or_else(|| other.get("results"))
            .or_else(|| other.get("items"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
    };

    rows.sort_by(|a, b| {
        let ca = a
            .get("created_at")
            .or_else(|| a.get("createdAt"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let cb = b
            .get("created_at")
            .or_else(|| b.get("createdAt"))
            .and_then(Value::as_str)
            .unwrap_or("");
        cb.cmp(ca)
    });

    let mapped: Vec<Value> = rows
        .into_iter()
        .filter_map(|r| map_monarr_request_to_seerr(&r, &filter))
        .collect();
    let total = mapped.len();
    let pages = total.div_ceil(take).max(1);
    let page = (skip / take) + 1;
    let slice: Vec<Value> = mapped.into_iter().skip(skip).take(take).collect();

    Json(json!({
        "pageInfo": {
            "pages": pages,
            "pageSize": take,
            "results": total,
            "page": page,
        },
        "results": slice,
    }))
    .into_response()
}

async fn seerr_request_submit(State(st): State<WebAppState>, Json(body): Json<Value>) -> Response {
    let media_type = body
        .get("mediaType")
        .or_else(|| body.get("media_type"))
        .or_else(|| body.get("kind"))
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    if media_type != "movie" && media_type != "tv" {
        return json_err(
            StatusCode::BAD_REQUEST,
            format!("invalid mediaType '{media_type}'; expected 'movie' or 'tv'"),
        );
    }
    let Some(media_id) = body
        .get("mediaId")
        .or_else(|| body.get("tmdb_id"))
        .or_else(|| body.get("tmdbId"))
        .and_then(Value::as_u64)
        .filter(|&id| id > 0)
    else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "positive integer 'mediaId' is required",
        );
    };

    if let Some(seasons_val) = body.get("seasons") {
        let valid_seasons = match seasons_val {
            Value::Null => true,
            Value::String(s) => {
                let t = s.trim();
                t.is_empty()
                    || t.eq_ignore_ascii_case("all")
                    || t.split(',')
                        .all(|p| p.trim().parse::<u64>().is_ok_and(|n| n > 0))
            }
            Value::Array(arr) => arr.iter().all(|v| v.as_u64().is_some_and(|n| n > 0)),
            _ => false,
        };
        if !valid_seasons {
            return json_err(
                StatusCode::BAD_REQUEST,
                "invalid 'seasons' field; expected 'all' or array of positive integers",
            );
        }
    }

    let payload = json!({
        "__action": "seerr_compat_request",
        "mediaType": media_type,
        "mediaId": media_id,
        "seasons": body.get("seasons").cloned().unwrap_or(Value::Null),
        "is4k": body.get("is4k").or_else(|| body.get("is_4k")).and_then(Value::as_bool).unwrap_or(false),
    });

    match st.control.submit_request(payload).await {
        Ok(v) => {
            let out = map_monarr_request_to_seerr(&v, "all").unwrap_or_else(|| {
                json!({
                    "id": v.get("id").cloned().unwrap_or(json!(1)),
                    "status": 2,
                    "type": media_type,
                    "media": {
                        "mediaType": media_type,
                        "tmdbId": media_id,
                        "status": 3,
                    }
                })
            });
            (StatusCode::CREATED, Json(out)).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

fn copy_camel(obj: &mut Map<String, Value>, snake_key: &str, camel_key: &str) {
    if !obj.contains_key(camel_key) {
        if let Some(val) = obj.get(snake_key).cloned() {
            obj.insert(camel_key.to_string(), val);
        }
    }
}

fn normalize_tmdb_item_to_seerr(mut val: Value, default_media_type: Option<&str>) -> Value {
    let Some(obj) = val.as_object_mut() else {
        return val;
    };
    copy_camel(obj, "release_date", "releaseDate");
    copy_camel(obj, "first_air_date", "firstAirDate");
    copy_camel(obj, "vote_average", "voteAverage");
    copy_camel(obj, "vote_count", "voteCount");
    copy_camel(obj, "poster_path", "posterPath");
    copy_camel(obj, "backdrop_path", "backdropPath");
    copy_camel(obj, "episode_run_time", "episodeRunTime");
    copy_camel(obj, "original_title", "originalTitle");
    copy_camel(obj, "original_name", "originalName");
    copy_camel(obj, "original_language", "originalLanguage");
    copy_camel(obj, "imdb_id", "imdbId");

    if !obj.contains_key("mediaType") {
        if let Some(mt) = obj
            .get("media_type")
            .and_then(Value::as_str)
            .or(default_media_type)
            .map(ToOwned::to_owned)
        {
            obj.insert("mediaType".to_string(), json!(mt));
        }
    }
    if let Some(seasons) = obj.get_mut("seasons").and_then(Value::as_array_mut) {
        for season in seasons {
            if let Some(so) = season.as_object_mut() {
                copy_camel(so, "season_number", "seasonNumber");
                copy_camel(so, "episode_count", "episodeCount");
                copy_camel(so, "air_date", "airDate");
                copy_camel(so, "poster_path", "posterPath");
            }
        }
    }
    val
}

fn normalize_discover_page(
    val: Value,
    default_media_type: Option<&str>,
    fallback_page: u64,
) -> Value {
    let page = val
        .get("page")
        .and_then(Value::as_u64)
        .unwrap_or(fallback_page);
    let results_raw = val
        .get("results")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let results: Vec<Value> = results_raw
        .into_iter()
        .map(|item| normalize_tmdb_item_to_seerr(item, default_media_type))
        .collect();
    let total_pages = val
        .get("totalPages")
        .or_else(|| val.get("total_pages"))
        .and_then(Value::as_u64)
        .unwrap_or(1);
    let total_results = val
        .get("totalResults")
        .or_else(|| val.get("total_results"))
        .and_then(Value::as_u64)
        .unwrap_or(results.len() as u64);
    json!({
        "page": page,
        "totalPages": total_pages,
        "totalResults": total_results,
        "results": results,
    })
}

fn map_monarr_request_to_seerr(r: &Value, filter: &str) -> Option<Value> {
    let kind = r
        .get("kind")
        .or_else(|| r.get("type"))
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_else(|| "movie".to_string());
    if kind != "movie" && kind != "tv" {
        return None;
    }

    let tmdb_id = r
        .get("tmdb_id")
        .and_then(Value::as_u64)
        .or_else(|| {
            r.get("external_id")
                .and_then(Value::as_str)
                .and_then(|s| s.strip_prefix("tmdb:"))
                .and_then(|s| s.parse::<u64>().ok())
        })
        .or_else(|| r.pointer("/media/tmdbId").and_then(Value::as_u64))?;

    let status_str = r
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("pending")
        .to_ascii_lowercase();
    let media_status_str = r
        .get("media_status")
        .and_then(Value::as_str)
        .unwrap_or(status_str.as_str())
        .to_ascii_lowercase();

    let req_status_code = match status_str.as_str() {
        "pending" => 1i64,
        "approved" | "processing" | "partially_available" | "available" => 2,
        "declined" => 3,
        "failed" => 4,
        _ => 1,
    };
    let media_status_code = match media_status_str.as_str() {
        "available" => 5i64,
        "partially_available" => 4,
        "processing" | "approved" => 3,
        "pending" => 2,
        _ => match status_str.as_str() {
            "available" => 5,
            "partially_available" => 4,
            "approved" | "processing" => 3,
            "pending" => 2,
            _ => 1,
        },
    };

    let matches_filter = match filter {
        "all" => true,
        "pending" => req_status_code == 1,
        "approved" => req_status_code == 2,
        "processing" => req_status_code == 2 && media_status_code == 3,
        "available" => media_status_code == 5,
        "unavailable" => media_status_code != 5,
        "failed" => req_status_code == 4,
        _ => true,
    };
    if !matches_filter {
        return None;
    }

    let created_at = r
        .get("created_at")
        .or_else(|| r.get("createdAt"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let plex_rk = r.get("plex_rating_key").and_then(Value::as_str);

    let mut media = json!({
        "mediaType": kind,
        "tmdbId": tmdb_id,
        "status": media_status_code,
    });
    if let Some(rk) = plex_rk.filter(|s| !s.trim().is_empty()) {
        media["ratingKey"] = json!(rk);
    }
    let seasons: Vec<Value> = r
        .get("season_numbers")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_i64)
                .map(|sn| json!({ "seasonNumber": sn }))
                .collect()
        })
        .unwrap_or_default();

    Some(json!({
        "id": r.get("id").cloned().unwrap_or(json!("0")),
        "status": req_status_code,
        "type": kind,
        "is4k": r.get("is_4k").and_then(Value::as_bool).unwrap_or(false),
        "createdAt": created_at,
        "seasons": seasons,
        "media": media,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{build_router, WebAppState};
    use async_trait::async_trait;
    use axum::body::{to_bytes, Body};
    use axum::http::Request;
    use monarr_core::{EventBus, ModuleDescriptor, ModuleId, ModuleState, MonarrError, Result};
    use monarr_kernel::ControlPlane;
    use std::sync::{Arc, Mutex};
    use tower::ServiceExt;

    struct SeerrCompatTestControl {
        submitted: Mutex<Vec<Value>>,
    }

    impl SeerrCompatTestControl {
        fn new() -> Self {
            Self {
                submitted: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl ControlPlane for SeerrCompatTestControl {
        async fn status_json(&self) -> Result<Value> {
            Ok(json!({ "ok": true }))
        }

        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            vec![ModuleDescriptor {
                id: ModuleId::Requests,
                display_name: "Requests".to_string(),
                description: "Requests".to_string(),
                compiled: true,
                enabled: true,
                state: ModuleState::Running,
                last_error: None,
            }]
        }

        async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
            Ok(ModuleDescriptor {
                id,
                display_name: "Requests".to_string(),
                description: "Requests".to_string(),
                compiled: true,
                enabled,
                state: ModuleState::Running,
                last_error: None,
            })
        }

        async fn get_redacted_config(&self) -> Result<Value> {
            Ok(json!({}))
        }

        async fn patch_config(&self, patch: Value) -> Result<Value> {
            Ok(patch)
        }

        async fn require_module_enabled(&self, _id: ModuleId) -> Result<()> {
            Ok(())
        }

        async fn list_requests(&self) -> Result<Value> {
            Ok(json!([
                {
                    "id": "req-movie-1",
                    "kind": "movie",
                    "title": "Fight Club",
                    "tmdb_id": 550,
                    "status": "approved",
                    "media_status": "available",
                    "plex_rating_key": "12345",
                    "created_at": "2026-12-06T12:00:00Z"
                },
                {
                    "id": "req-tv-2",
                    "kind": "tv",
                    "title": "Severance",
                    "tmdb_id": 95396,
                    "status": "pending",
                    "media_status": "pending",
                    "season_numbers": [1, 2],
                    "created_at": "2026-12-06T13:00:00Z"
                }
            ]))
        }

        async fn submit_request(&self, req: Value) -> Result<Value> {
            self.submitted.lock().unwrap().push(req.clone());
            if req.get("__action").and_then(Value::as_str) == Some("seerr_compat_request") {
                return Ok(json!({
                    "id": "req-created-99",
                    "kind": req["mediaType"],
                    "title": "New Item",
                    "tmdb_id": req["mediaId"],
                    "status": "approved",
                    "media_status": "processing",
                    "season_numbers": [1],
                    "created_at": "2026-12-06T18:00:00Z"
                }));
            }
            let Some(d) = req.get("__discover") else {
                return Ok(json!({}));
            };
            let mode = d.get("mode").and_then(Value::as_str).unwrap_or("");
            match mode {
                "genres" => Ok(json!({
                    "genres": [{ "id": 28, "name": "Action" }]
                })),
                "detail" => {
                    let tid = d.get("tmdb_id").and_then(Value::as_u64).unwrap_or(0);
                    if tid == 999_999_999 {
                        return Err(MonarrError::NotFound("TMDB 404".into()));
                    }
                    let kind = d.get("kind").and_then(Value::as_str).unwrap_or("movie");
                    if kind == "tv" {
                        Ok(json!({
                            "id": tid,
                            "name": "Severance",
                            "first_air_date": "2022-02-18",
                            "vote_average": 8.4,
                            "poster_path": "/p.jpg",
                            "backdrop_path": "/b.jpg",
                            "episode_run_time": [50],
                            "genres": [{ "id": 18, "name": "Drama" }],
                            "seasons": [{ "season_number": 1, "episode_count": 9, "name": "Season 1" }],
                            "mediaInfo": { "status": 4, "ratingKey": "777", "seasons": [{ "seasonNumber": 1, "status": 4 }] }
                        }))
                    } else {
                        Ok(json!({
                            "id": tid,
                            "title": "Fight Club",
                            "release_date": "1999-10-15",
                            "vote_average": 8.4,
                            "poster_path": "/p.jpg",
                            "backdrop_path": "/b.jpg",
                            "runtime": 139,
                            "genres": [{ "id": 18, "name": "Drama" }],
                            "mediaInfo": { "status": 5, "ratingKey": "5500" }
                        }))
                    }
                }
                _ => Ok(json!({
                    "page": d.get("page").and_then(Value::as_u64).unwrap_or(1),
                    "total_pages": 3,
                    "total_results": 42,
                    "results": [
                        {
                            "id": 550,
                            "tmdb_id": 550,
                            "title": "Fight Club",
                            "release_date": "1999-10-15",
                            "vote_average": 8.4,
                            "poster_path": "/p.jpg",
                            "backdrop_path": "/b.jpg",
                            "media_type": "movie",
                            "availability_status": "available",
                            "mediaInfo": { "status": 5, "ratingKey": "5500" }
                        }
                    ]
                })),
            }
        }
    }

    async fn call_seerr(
        app: &axum::Router,
        method: &str,
        uri: &str,
        api_key: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut builder = Request::builder().method(method).uri(uri);
        if let Some(k) = api_key {
            builder = builder.header("X-Api-Key", k);
        }
        let req = if let Some(b) = body {
            builder
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(b.to_string()))
                .unwrap()
        } else {
            builder.body(Body::empty()).unwrap()
        };
        let resp = app.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let json_val = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, json_val)
    }

    #[tokio::test]
    async fn seerr_compat_auth_discover_detail_and_requests_work() {
        let ctrl = Arc::new(SeerrCompatTestControl::new());
        let cfg = WebConfig {
            auth_token: Some(SecretString::new("admin-tok")),
            seerr_compat_api_key: Some(SecretString::new("seerr-key-123")),
            auth_bypass_local_lan: true,
            ..Default::default()
        };
        let app = build_router(
            WebAppState {
                cfg,
                control: ctrl.clone(),
                mcp: None,
                events: EventBus::new(8),
            },
            None,
        );

        // Fail-closed auth: missing or wrong X-Api-Key must return 401 even with LAN bypass.
        let (s, _) = call_seerr(&app, "GET", "/seerr/api/v1/status", None, None).await;
        assert_eq!(s, StatusCode::UNAUTHORIZED);
        let (s, _) = call_seerr(&app, "GET", "/seerr/api/v1/status", Some("admin-tok"), None).await;
        assert_eq!(s, StatusCode::UNAUTHORIZED);

        // Valid dedicated key succeeds.
        let (s, st_val) = call_seerr(
            &app,
            "GET",
            "/seerr/api/v1/status",
            Some("seerr-key-123"),
            None,
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(st_val["version"], "0.1.0-monarr");

        // Genres returns raw array.
        let (s, genres) = call_seerr(
            &app,
            "GET",
            "/seerr/api/v1/genres/movie",
            Some("seerr-key-123"),
            None,
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(genres.as_array().unwrap()[0]["name"], "Action");

        // Invalid media_type returns 400.
        let (s, _) = call_seerr(
            &app,
            "GET",
            "/seerr/api/v1/genres/anime",
            Some("seerr-key-123"),
            None,
        )
        .await;
        assert_eq!(s, StatusCode::BAD_REQUEST);

        // Discover trending normalizes camelCase fields + mediaInfo.
        let (s, disc) = call_seerr(
            &app,
            "GET",
            "/seerr/api/v1/discover/trending?page=1",
            Some("seerr-key-123"),
            None,
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(disc["totalPages"], 3);
        assert_eq!(disc["results"][0]["releaseDate"], "1999-10-15");
        assert_eq!(disc["results"][0]["posterPath"], "/p.jpg");
        assert_eq!(disc["results"][0]["mediaInfo"]["ratingKey"], "5500");

        // Movie 404 maps cleanly to HTTP 404.
        let (s, _) = call_seerr(
            &app,
            "GET",
            "/seerr/api/v1/movie/999999999",
            Some("seerr-key-123"),
            None,
        )
        .await;
        assert_eq!(s, StatusCode::NOT_FOUND);

        // TV detail normalizes seasons camelCase.
        let (s, tv) = call_seerr(
            &app,
            "GET",
            "/seerr/api/v1/tv/95396",
            Some("seerr-key-123"),
            None,
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(tv["firstAirDate"], "2022-02-18");
        assert_eq!(tv["seasons"][0]["seasonNumber"], 1);
        assert_eq!(tv["mediaInfo"]["ratingKey"], "777");

        // GET /request filters and sorts newest first.
        let (s, reqs) = call_seerr(
            &app,
            "GET",
            "/seerr/api/v1/request?take=10&skip=0&filter=all",
            Some("seerr-key-123"),
            None,
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(reqs["pageInfo"]["results"], 2);
        assert_eq!(reqs["results"][0]["media"]["tmdbId"], 95396);
        assert_eq!(reqs["results"][1]["media"]["ratingKey"], "12345");

        // POST /request submits and returns 201.
        let (s, created) = call_seerr(
            &app,
            "POST",
            "/seerr/api/v1/request",
            Some("seerr-key-123"),
            Some(json!({ "mediaType": "tv", "mediaId": 203857, "seasons": [1, 2] })),
        )
        .await;
        assert_eq!(s, StatusCode::CREATED);
        assert_eq!(created["status"], 2);
        assert_eq!(created["media"]["tmdbId"], 203857);

        // Search and genre discover routes work, and invalid payloads fail 400.
        let (s, srch) = call_seerr(
            &app,
            "GET",
            "/seerr/api/v1/search?query=Fight%20Club&page=1",
            Some("seerr-key-123"),
            None,
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(srch["results"][0]["title"], "Fight Club");

        let (s, gmov) = call_seerr(
            &app,
            "GET",
            "/seerr/api/v1/discover/movies/genre/28?page=1",
            Some("seerr-key-123"),
            None,
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(gmov["results"][0]["mediaType"], "movie");

        let (s, _) = call_seerr(
            &app,
            "POST",
            "/seerr/api/v1/request",
            Some("seerr-key-123"),
            Some(json!({ "mediaType": "tv", "mediaId": 203857, "seasons": [-1] })),
        )
        .await;
        assert_eq!(s, StatusCode::BAD_REQUEST);

        // Native /api/v1/discover/trending delegates to __discover when non-empty results exist.
        let req = Request::builder()
            .method("GET")
            .uri("/api/v1/discover/trending")
            .header(header::AUTHORIZATION, "Bearer admin-tok")
            .body(Body::empty())
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let native_disc: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(native_disc["results"][0]["title"], "Fight Club");
        assert_eq!(native_disc["results"][0]["monarr_status"], "available");
    }
}
