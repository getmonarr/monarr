//! Overseerr / Jellyseerr v1 compatibility shim mounted at `/seerr/api/v1/...`.
//!
//! Provides fail-closed `X-Api-Key` / `Bearer` authenticated endpoints consumed by
//! external Seerr clients (such as `living-room-gateway`) over Monarr's unified
//! TMDB discovery, catalog/Plex availability, and `RequestsEngine` state.

mod discovery;
mod v1_extended;
mod v1_routes;

use crate::auth::AuthPrincipal;
use crate::{check_auth, json_err, parse_optional_json_body, EffectiveWebConfig, WebAppState};
use axum::body::Bytes;
use axum::extract::{Extension, Path as AxumPath, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use monarr_core::config::WebConfig;
use monarr_core::{MediaKind, MonarrError, SecretString};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use v1_routes::seerr_err_response;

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
        .route(
            "/api/v1/status/appdata",
            get(v1_routes::seerr_status_appdata),
        )
        .route(
            "/api/v1/settings/about",
            get(v1_routes::seerr_settings_about),
        )
        .route(
            "/api/v1/settings/public",
            get(v1_extended::seerr_settings_public),
        )
        .route(
            "/api/v1/service/radarr",
            get(v1_extended::seerr_service_radarr_list),
        )
        .route(
            "/api/v1/service/radarr/{radarrId}",
            get(v1_extended::seerr_service_radarr_detail),
        )
        .route(
            "/api/v1/service/sonarr",
            get(v1_extended::seerr_service_sonarr_list),
        )
        .route(
            "/api/v1/service/sonarr/{sonarrId}",
            get(v1_extended::seerr_service_sonarr_detail),
        )
        .route(
            "/api/v1/service/sonarr/lookup/{tmdbId}",
            get(v1_extended::seerr_service_sonarr_lookup),
        )
        .route("/api/v1/auth/me", get(seerr_auth_me))
        .route("/api/v1/auth/local", post(v1_routes::seerr_auth_local))
        .route("/api/v1/auth/plex", post(v1_extended::seerr_auth_plex))
        .route(
            "/api/v1/auth/jellyfin",
            post(v1_extended::seerr_auth_jellyfin),
        )
        .route("/api/v1/auth/logout", post(v1_routes::seerr_auth_logout))
        .route(
            "/api/v1/auth/reset-password",
            post(v1_extended::seerr_auth_reset_password_request),
        )
        .route(
            "/api/v1/auth/reset-password/{guid}",
            post(v1_extended::seerr_auth_reset_password_confirm),
        )
        .route("/api/v1/search", get(seerr_search))
        .route("/api/v1/search/company", get(discovery::search_company))
        .route("/api/v1/search/keyword", get(discovery::search_keyword))
        .route("/api/v1/studio/{studioId}", get(discovery::studio))
        .route("/api/v1/network/{networkId}", get(discovery::network))
        .route("/api/v1/keyword/{keywordId}", get(discovery::keyword))
        .route("/api/v1/watchproviders/regions", get(discovery::regions))
        .route(
            "/api/v1/watchproviders/movies",
            get(discovery::movie_providers),
        )
        .route("/api/v1/watchproviders/tv", get(discovery::tv_providers))
        .route(
            "/api/v1/certifications/movie",
            get(discovery::movie_certifications),
        )
        .route(
            "/api/v1/certifications/tv",
            get(discovery::tv_certifications),
        )
        .route("/api/v1/discover/trending", get(seerr_discover_trending))
        .route("/api/v1/discover/movies", get(discovery::movies))
        .route(
            "/api/v1/discover/movies/language/{language}",
            get(discovery::movie_language),
        )
        .route(
            "/api/v1/discover/movies/upcoming",
            get(seerr_discover_movies_upcoming),
        )
        .route(
            "/api/v1/discover/movies/genre/{gid}",
            get(seerr_discover_movie_genre),
        )
        .route(
            "/api/v1/discover/movies/studio/{studioId}",
            get(v1_extended::seerr_discover_studio),
        )
        .route(
            "/api/v1/discover/studio/{studioId}",
            get(v1_extended::seerr_discover_studio),
        )
        .route("/api/v1/discover/tv", get(discovery::tv))
        .route(
            "/api/v1/discover/tv/language/{language}",
            get(discovery::tv_language),
        )
        .route(
            "/api/v1/discover/tv/upcoming",
            get(seerr_discover_tv_upcoming),
        )
        .route(
            "/api/v1/discover/tv/genre/{gid}",
            get(seerr_discover_tv_genre),
        )
        .route(
            "/api/v1/discover/tv/network/{networkId}",
            get(v1_extended::seerr_discover_network),
        )
        .route(
            "/api/v1/discover/network/{networkId}",
            get(v1_extended::seerr_discover_network),
        )
        .route(
            "/api/v1/discover/genreslider/movie",
            get(v1_extended::seerr_discover_genreslider_movie),
        )
        .route(
            "/api/v1/discover/genreslider/tv",
            get(v1_extended::seerr_discover_genreslider_tv),
        )
        .route(
            "/api/v1/discover/keyword/{keywordId}",
            get(v1_extended::seerr_discover_keyword),
        )
        .route(
            "/api/v1/discover/keyword/{keywordId}/movies",
            get(v1_extended::seerr_discover_keyword),
        )
        .route(
            "/api/v1/discover/watchlist",
            get(v1_extended::seerr_discover_watchlist),
        )
        .route("/api/v1/genres/movie", get(v1_routes::seerr_genres_movie))
        .route("/api/v1/genres/tv", get(v1_routes::seerr_genres_tv))
        .route("/api/v1/genres/{media_type}", get(seerr_genres))
        .route("/api/v1/regions", get(v1_routes::seerr_regions))
        .route("/api/v1/languages", get(v1_routes::seerr_languages))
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
            "/api/v1/tv/{tvId}/season/{seasonNumber}",
            get(v1_extended::seerr_tv_season_detail),
        )
        .route(
            "/api/v1/collection/{collectionId}",
            get(v1_extended::seerr_collection_detail),
        )
        .route(
            "/api/v1/person/{personId}",
            get(v1_extended::seerr_person_detail),
        )
        .route(
            "/api/v1/person/{personId}/combined_credits",
            get(v1_extended::seerr_person_combined_credits),
        )
        .route(
            "/api/v1/request",
            get(seerr_requests_list).post(seerr_request_submit),
        )
        .route("/api/v1/request/count", get(seerr_requests_count))
        .route(
            "/api/v1/request/{requestId}",
            get(seerr_request_detail)
                .put(v1_extended::seerr_request_update)
                .delete(v1_routes::seerr_request_delete),
        )
        .route(
            "/api/v1/request/{requestId}/retry",
            post(v1_extended::seerr_request_retry),
        )
        .route(
            "/api/v1/request/{requestId}/{status}",
            post(seerr_request_decision),
        )
        .route(
            "/api/v1/user",
            get(v1_routes::seerr_users_list).post(v1_routes::seerr_users_create),
        )
        .route(
            "/api/v1/user/import-from-plex",
            post(v1_extended::seerr_users_import_from_plex),
        )
        .route(
            "/api/v1/user/import-from-jellyfin",
            post(v1_extended::seerr_users_import_from_jellyfin),
        )
        .route(
            "/api/v1/user/{userId}",
            get(v1_routes::seerr_user_detail)
                .put(v1_routes::seerr_user_update)
                .delete(v1_routes::seerr_user_delete),
        )
        .route(
            "/api/v1/user/{userId}/requests",
            get(v1_routes::seerr_user_requests),
        )
        .route(
            "/api/v1/user/{userId}/quota",
            get(v1_routes::seerr_user_quota),
        )
        .route(
            "/api/v1/user/{userId}/watchlist",
            get(v1_extended::seerr_user_watchlist),
        )
        .route(
            "/api/v1/user/{userId}/watch_data",
            get(v1_extended::seerr_user_watch_data),
        )
        .route(
            "/api/v1/user/{userId}/settings/main",
            get(v1_extended::seerr_user_settings_main_get)
                .post(v1_extended::seerr_user_settings_main_post),
        )
        .route(
            "/api/v1/user/{userId}/settings/permissions",
            get(v1_extended::seerr_user_settings_permissions_get)
                .post(v1_extended::seerr_user_settings_permissions_post),
        )
        .route(
            "/api/v1/user/{userId}/settings/password",
            get(v1_extended::seerr_user_settings_password_get)
                .post(v1_extended::seerr_user_settings_password_post),
        )
        .route(
            "/api/v1/user/{userId}/settings/notifications",
            get(v1_extended::seerr_user_settings_notifications_get)
                .post(v1_extended::seerr_user_settings_notifications_post),
        )
        .route(
            "/api/v1/user/{userId}/settings/linked-accounts/plex",
            post(v1_extended::seerr_user_linked_plex_post)
                .delete(v1_extended::seerr_user_linked_plex_delete),
        )
        .route(
            "/api/v1/user/{userId}/settings/linked-accounts/jellyfin",
            post(v1_extended::seerr_user_linked_jellyfin_post)
                .delete(v1_extended::seerr_user_linked_jellyfin_delete),
        )
        .route(
            "/api/v1/watchlist",
            get(v1_extended::seerr_watchlist_get).post(v1_extended::seerr_watchlist_add),
        )
        .route(
            "/api/v1/watchlist/{tmdbId}",
            axum::routing::delete(v1_extended::seerr_watchlist_delete),
        )
        .route("/api/v1/media", get(v1_extended::seerr_media_list))
        .route(
            "/api/v1/media/{mediaId}",
            axum::routing::delete(v1_extended::seerr_media_delete),
        )
        .route(
            "/api/v1/media/{mediaId}/watch_data",
            get(v1_extended::seerr_media_watch_data),
        )
        .route(
            "/api/v1/media/{mediaId}/file",
            axum::routing::delete(v1_extended::seerr_media_file_delete),
        )
        .route(
            "/api/v1/media/{mediaId}/{status}",
            post(v1_extended::seerr_media_status_update),
        )
        .route(
            "/api/v1/overrideRule",
            get(v1_extended::seerr_override_rules_list)
                .post(v1_extended::seerr_override_rules_create),
        )
        .route(
            "/api/v1/overrideRule/advancedRequest",
            post(v1_extended::seerr_override_rule_advanced_request),
        )
        .route(
            "/api/v1/overrideRule/{ruleId}",
            axum::routing::put(v1_extended::seerr_override_rules_update)
                .delete(v1_extended::seerr_override_rules_delete),
        )
        .route(
            "/api/v1/blocklist",
            get(v1_extended::seerr_blocklist_list).post(v1_extended::seerr_blocklist_add),
        )
        .route(
            "/api/v1/blocklist/{tmdbId}",
            get(v1_extended::seerr_blocklist_get).delete(v1_extended::seerr_blocklist_delete),
        )
        .route(
            "/api/v1/blocklist/collection/{collectionId}",
            post(v1_extended::seerr_blocklist_collection_add)
                .delete(v1_extended::seerr_blocklist_collection_delete),
        )
        .route(
            "/api/v1/blacklist",
            get(v1_extended::seerr_blocklist_list).post(v1_extended::seerr_blocklist_add),
        )
        .route(
            "/api/v1/blacklist/{tmdbId}",
            get(v1_extended::seerr_blocklist_get).delete(v1_extended::seerr_blocklist_delete),
        )
        .route(
            "/api/v1/issue",
            get(v1_routes::seerr_issues_list).post(v1_routes::seerr_issue_create),
        )
        .route("/api/v1/issue/count", get(v1_routes::seerr_issues_count))
        .route(
            "/api/v1/issue/{issueId}",
            get(v1_routes::seerr_issue_detail).delete(v1_extended::seerr_issue_delete),
        )
        .route(
            "/api/v1/issue/{issueId}/comment",
            post(v1_routes::seerr_issue_comment),
        )
        .route(
            "/api/v1/issue/{issueId}/{status}",
            post(v1_routes::seerr_issue_status),
        )
        .route(
            "/api/v1/issueComment/{commentId}",
            get(v1_extended::seerr_issue_comment_get)
                .put(v1_extended::seerr_issue_comment_update)
                .delete(v1_extended::seerr_issue_comment_delete),
        )
}

/// Native `/api/v1/requests/*` extension routes that operate independently of
/// the Seerr compatibility shim (`enable_seerr_compat == false`).
pub(crate) fn native_requests_extensions_router() -> Router<WebAppState> {
    Router::new()
        .route(
            "/api/v1/requests/service-defaults",
            get(v1_extended::native_requests_service_defaults),
        )
        .route(
            "/api/v1/requests/blocklist/{tmdb_id}",
            get(v1_extended::native_requests_blocklist_get),
        )
        .route(
            "/api/v1/requests/rules/evaluate",
            post(v1_extended::native_requests_rules_evaluate),
        )
        .route(
            "/api/v1/requests/watch-data/{media_id}",
            get(v1_extended::native_requests_watch_data),
        )
        .route(
            "/api/v1/requests/media/{media_id}/files",
            axum::routing::delete(v1_extended::native_requests_media_files_detach),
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

fn has_ambiguous_session_cookie(headers: &HeaderMap) -> bool {
    let mut count = 0usize;
    for hv in headers.get_all(header::COOKIE) {
        let Ok(raw) = hv.to_str() else {
            return true;
        };
        for part in raw.split(';') {
            if let Some((k, _)) = part.trim().split_once('=') {
                if k.trim() == crate::auth::SESSION_COOKIE_NAME {
                    count += 1;
                    if count > 1 {
                        return true;
                    }
                }
            }
        }
    }
    false
}

fn user_record_is_enabled(user_obj: &Map<String, Value>) -> bool {
    for key in ["enabled", "active", "is_active"] {
        if let Some(v) = user_obj.get(key) {
            if v.as_bool() != Some(true) {
                return false;
            }
        }
    }
    if let Some(v) = user_obj.get("disabled") {
        if v.as_bool() != Some(false) {
            return false;
        }
    }
    if let Some(v) = user_obj.get("status") {
        let Some(s) = v.as_str() else {
            return false;
        };
        let norm = s.trim();
        if !norm.eq_ignore_ascii_case("active") && !norm.eq_ignore_ascii_case("enabled") {
            return false;
        }
    }
    true
}

fn parse_required_user_timestamp(
    user_obj: &Map<String, Value>,
    snake_key: &str,
    camel_key: &str,
) -> std::result::Result<String, Response> {
    let Some(raw_val) = user_obj.get(snake_key).or_else(|| user_obj.get(camel_key)) else {
        return Err(unauth_response());
    };
    let Some(raw_str) = raw_val.as_str() else {
        return Err(unauth_response());
    };
    let trimmed = raw_str.trim();
    if trimmed.is_empty() || chrono::DateTime::parse_from_rfc3339(trimmed).is_err() {
        return Err(unauth_response());
    }
    Ok(trimmed.to_string())
}

fn parse_optional_user_email(
    user_obj: &Map<String, Value>,
) -> std::result::Result<String, Response> {
    match user_obj.get("email") {
        None | Some(Value::Null) => Ok(String::new()),
        Some(Value::String(s)) => Ok(s.trim().to_string()),
        Some(_) => Err(unauth_response()),
    }
}

async fn seerr_auth_me(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    principal_ext: Option<Extension<Option<AuthPrincipal>>>,
    headers: HeaderMap,
    uri: Uri,
    Query(raw_pairs): Query<Vec<(String, String)>>,
) -> Response {
    let eff_cfg = effective_web_config(&st, eff_cfg_ext.as_ref());
    if !eff_cfg.enable_seerr_compat {
        return StatusCode::NOT_FOUND.into_response();
    }
    if !eff_cfg.enable_requests_portal {
        return json_err(StatusCode::FORBIDDEN, "requests portal is disabled");
    }

    if crate::auth::has_seerr_api_key_credential(&headers, uri.query()) {
        return json_err(
            StatusCode::FORBIDDEN,
            "forbidden: api key credentials are not permitted",
        );
    }
    if !raw_pairs.is_empty() || uri.query().is_some_and(|q| !q.is_empty()) {
        return json_err(StatusCode::BAD_REQUEST, "unsupported query parameter");
    }

    let has_cookie = crate::auth::extract_session_cookie(&headers).is_some();
    let has_bearer = crate::auth::extract_bearer_token(&headers).is_some();
    if headers.get_all(header::AUTHORIZATION).iter().count() > 1
        || has_ambiguous_session_cookie(&headers)
        || (has_cookie && has_bearer)
    {
        return unauth_response();
    }
    if !has_cookie && !has_bearer {
        return unauth_response();
    }

    let principal = principal_ext.as_ref().and_then(|Extension(p)| p.as_ref());
    let Some(p) = principal else {
        return unauth_response();
    };
    if p.kind != "session" {
        return json_err(
            StatusCode::FORBIDDEN,
            "forbidden: session principal required",
        );
    }

    let Some(uid) = p
        .user_id
        .as_deref()
        .filter(|s| !s.is_empty() && *s == s.trim())
    else {
        return unauth_response();
    };
    let Some(user_obj) = p.raw_user.as_ref().and_then(Value::as_object) else {
        return unauth_response();
    };
    let Some(raw_uid) = user_obj.get("id").and_then(Value::as_str) else {
        return unauth_response();
    };
    if raw_uid.trim().is_empty() || raw_uid != raw_uid.trim() || raw_uid != uid {
        return unauth_response();
    }
    if !user_record_is_enabled(user_obj) {
        return json_err(StatusCode::FORBIDDEN, "user account is disabled");
    }

    let Some(username) = user_obj
        .get("username")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return unauth_response();
    };
    if username != p.username {
        return unauth_response();
    }

    let email = match parse_optional_user_email(user_obj) {
        Ok(e) => e,
        Err(resp) => return resp,
    };
    let created_at = match parse_required_user_timestamp(user_obj, "created_at", "createdAt") {
        Ok(ts) => ts,
        Err(resp) => return resp,
    };
    let updated_at = match parse_required_user_timestamp(user_obj, "updated_at", "updatedAt") {
        Ok(ts) => ts,
        Err(resp) => return resp,
    };

    let compat_id = match st.control.seerr_compat_user_id(uid).await {
        Ok(id) if id > 0 && id <= MAX_SEERR_NUMERIC_ID => id,
        Ok(_) => {
            return json_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "invalid compat user id mapping",
            );
        }
        Err(e) => return seerr_err_response(&e),
    };

    let mut resp = Json(json!({
        "id": compat_id,
        "username": username,
        "email": email,
        "createdAt": created_at,
        "updatedAt": updated_at,
    }))
    .into_response();
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    resp
}

async fn run_discover_list(
    st: &WebAppState,
    payload: Value,
    default_media_type: Option<&str>,
    fallback_page: u64,
) -> Response {
    let search = payload["mode"] == "search_multi";
    let language = payload["original_language"]
        .as_str()
        .map(discovery::language_label);
    match st
        .control
        .submit_request(json!({ "__discover": payload }))
        .await
    {
        Ok(v) => {
            let mut page_json = normalize_discover_page(v, default_media_type, fallback_page);
            if let Some(label) = language {
                page_json["language"] = label;
            }
            if !search {
                use crate::auth::tracking::{filter_feed, Source};
                if let Err(resp) = filter_feed(
                    st,
                    &mut page_json,
                    default_media_type.unwrap_or("movie"),
                    Source::Seerr,
                )
                .await
                {
                    return resp;
                }
            }
            v1_extended::enrich_discover_media_info(st, &mut page_json).await;
            crate::auth::with_no_store_private(Json(page_json).into_response())
        }
        Err(e) => seerr_err_response(&e),
    }
}

async fn seerr_search(
    State(st): State<WebAppState>,
    Query(q): Query<DiscoverPageQuery>,
) -> Response {
    let page = q.page.unwrap_or(1).clamp(1, 500);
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
            "language": q.language,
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
    let page = q.page.unwrap_or(1).clamp(1, 500);
    run_discover_list(
        &st,
        json!({
            "mode": "trending_all",
            "language": q.language,
            "page": page,
        }),
        None,
        page,
    )
    .await
}

async fn seerr_discover_movies_upcoming(
    State(st): State<WebAppState>,
    Query(q): Query<DiscoverPageQuery>,
) -> Response {
    let page = q.page.unwrap_or(1).clamp(1, 500);
    run_discover_list(
        &st,
        json!({
            "mode": "upcoming_movies",
            "kind": "movie",
            "language": q.language,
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
    let page = q.page.unwrap_or(1).clamp(1, 500);
    run_discover_list(
        &st,
        json!({
            "mode": "discover",
            "kind": "movie",
            "genre": genre_id.to_string(),
            "language": q.language,
            "page": page,
        }),
        Some("movie"),
        page,
    )
    .await
}

async fn seerr_discover_tv_upcoming(
    State(st): State<WebAppState>,
    Query(q): Query<DiscoverPageQuery>,
) -> Response {
    let page = q.page.unwrap_or(1).clamp(1, 500);
    run_discover_list(
        &st,
        json!({
            "mode": "upcoming_tv",
            "kind": "tv",
            "language": q.language,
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
    let page = q.page.unwrap_or(1).clamp(1, 500);
    run_discover_list(
        &st,
        json!({
            "mode": "discover",
            "kind": "tv",
            "genre": genre_id.to_string(),
            "language": q.language,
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
        Err(e) => seerr_err_response(&e),
    }
}

async fn run_detail(st: &WebAppState, kind: &str, raw_id: &str, q: DiscoverPageQuery) -> Response {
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
                "language": q.language,
            }
        }))
        .await
    {
        Ok(v) => Json(normalize_tmdb_item_to_seerr(v, Some(kind))).into_response(),
        Err(e) => seerr_err_response(&e),
    }
}

async fn run_related(
    st: &WebAppState,
    kind: &str,
    raw_id: &str,
    mode: &str,
    q: DiscoverPageQuery,
) -> Response {
    let page = q.page.unwrap_or(1).clamp(1, 500);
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
            "language": q.language,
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
    Query(q): Query<DiscoverPageQuery>,
) -> Response {
    run_detail(&st, "movie", &id, q).await
}

async fn seerr_movie_recommendations(
    State(st): State<WebAppState>,
    AxumPath(id): AxumPath<String>,
    Query(q): Query<DiscoverPageQuery>,
) -> Response {
    run_related(&st, "movie", &id, "recommendations", q).await
}

async fn seerr_movie_similar(
    State(st): State<WebAppState>,
    AxumPath(id): AxumPath<String>,
    Query(q): Query<DiscoverPageQuery>,
) -> Response {
    run_related(&st, "movie", &id, "similar", q).await
}

async fn seerr_tv_detail(
    State(st): State<WebAppState>,
    AxumPath(id): AxumPath<String>,
    Query(q): Query<DiscoverPageQuery>,
) -> Response {
    run_detail(&st, "tv", &id, q).await
}

async fn seerr_tv_recommendations(
    State(st): State<WebAppState>,
    AxumPath(id): AxumPath<String>,
    Query(q): Query<DiscoverPageQuery>,
) -> Response {
    run_related(&st, "tv", &id, "recommendations", q).await
}

async fn seerr_tv_similar(
    State(st): State<WebAppState>,
    AxumPath(id): AxumPath<String>,
    Query(q): Query<DiscoverPageQuery>,
) -> Response {
    run_related(&st, "tv", &id, "similar", q).await
}

fn reject_unexpected_query_params(
    params: &std::collections::BTreeMap<String, String>,
    allowed: &[&str],
) -> std::result::Result<(), Response> {
    if params.keys().any(|k| !allowed.contains(&k.as_str())) {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "unsupported query parameter",
        ));
    }
    Ok(())
}

fn validate_request_id(raw: &str) -> std::result::Result<&str, Response> {
    let invalid = || json_err(StatusCode::BAD_REQUEST, "invalid request id");
    if raw.is_empty() || raw != raw.trim() || raw.len() > 128 {
        return Err(invalid());
    }
    if raw == "0" || raw.starts_with('-') || raw == "." || raw == ".." || raw.contains("..") {
        return Err(invalid());
    }
    if raw.chars().any(|c| {
        c.is_control()
            || c.is_whitespace()
            || matches!(c, '/' | '\\' | '?' | '#' | '*' | '%' | '&' | '=' | ',')
    }) {
        return Err(invalid());
    }
    Ok(raw)
}

const MAX_SEERR_NUMERIC_ID: u64 = 9_007_199_254_740_991;

fn effective_web_config<'a>(
    st: &'a WebAppState,
    eff_cfg_ext: Option<&'a Extension<EffectiveWebConfig>>,
) -> &'a WebConfig {
    eff_cfg_ext
        .map(|Extension(c)| c.0.as_ref())
        .unwrap_or(&st.cfg)
}

fn parse_canonical_numeric_request_id(raw: &str) -> std::result::Result<u64, Response> {
    let valid_raw = validate_request_id(raw)?;
    let invalid = || json_err(StatusCode::BAD_REQUEST, "invalid numeric request id");
    if valid_raw.starts_with('0') || !valid_raw.bytes().all(|b| b.is_ascii_digit()) {
        return Err(invalid());
    }
    valid_raw
        .parse::<u64>()
        .ok()
        .filter(|&n| n > 0 && n <= MAX_SEERR_NUMERIC_ID)
        .ok_or_else(invalid)
}

fn validate_numeric_id_map(
    raw_map: std::collections::HashMap<String, u64>,
    entries: &[ValidatedSeerrRequest],
) -> std::result::Result<std::collections::HashMap<String, u64>, &'static str> {
    let mut seen_numeric_ids = std::collections::HashSet::with_capacity(raw_map.len());
    for (native_id, &num_id) in &raw_map {
        if native_id.is_empty() || native_id != native_id.trim() {
            return Err("numeric id map contains an invalid native request id");
        }
        if num_id == 0 || num_id > MAX_SEERR_NUMERIC_ID {
            return Err("numeric id map contains an out-of-range request id");
        }
        if !seen_numeric_ids.insert(num_id) {
            return Err("numeric id map contains a duplicate numeric request id");
        }
    }
    for entry in entries {
        if !raw_map.contains_key(&entry.id) {
            return Err("missing numeric request id mapping");
        }
    }
    Ok(raw_map)
}

async fn load_validated_numeric_id_map(
    st: &WebAppState,
    entries: &[ValidatedSeerrRequest],
) -> std::result::Result<std::collections::HashMap<String, u64>, Response> {
    let raw_map = match st.control.seerr_compat_request_ids().await {
        Ok(map) => map,
        Err(e) => return Err(seerr_err_response(&e)),
    };
    validate_numeric_id_map(raw_map, entries).map_err(unmappable_list_response)
}

fn canonical_mapped_request_id(req: &Value) -> std::result::Result<String, &'static str> {
    match req.get("id") {
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                Err("record has no persisted request id")
            } else {
                Ok(trimmed.to_string())
            }
        }
        Some(Value::Number(n)) => n
            .as_u64()
            .filter(|&id| id > 0)
            .map(|id| id.to_string())
            .ok_or("record has no persisted request id"),
        _ => Err("record has no persisted request id"),
    }
}

#[derive(Clone, Copy)]
enum SeerrRequestReadScope<'a> {
    Global,
    UserSession(&'a str),
}

fn resolve_seerr_read_scope<'a>(
    cfg: &WebConfig,
    principal: Option<&'a AuthPrincipal>,
    headers: &HeaderMap,
    raw_params: &std::collections::BTreeMap<String, String>,
) -> std::result::Result<SeerrRequestReadScope<'a>, Response> {
    if !cfg.enable_seerr_compat {
        return Err(StatusCode::NOT_FOUND.into_response());
    }
    match principal {
        Some(p) if p.kind == "session" => {
            if !cfg.enable_requests_portal {
                return Err(json_err(
                    StatusCode::FORBIDDEN,
                    "requests portal is disabled",
                ));
            }
            let has_x_api_key = headers.contains_key("x-api-key");
            let has_query_apikey = raw_params.contains_key("apikey");
            let has_cookie_and_bearer = crate::auth::extract_session_cookie(headers).is_some()
                && crate::auth::extract_bearer_token(headers).is_some();
            if has_x_api_key || has_query_apikey || has_cookie_and_bearer {
                return Err(unauth_response());
            }
            let Some(uid) = p
                .user_id
                .as_deref()
                .filter(|s| !s.is_empty() && *s == s.trim())
            else {
                return Err(unauth_response());
            };
            Ok(SeerrRequestReadScope::UserSession(uid))
        }
        Some(p) => {
            if !p.is_admin || !matches!(p.kind.as_str(), "admin_token" | "lan_bypass") {
                return Err(json_err(
                    StatusCode::FORBIDDEN,
                    "forbidden: principal cannot access global request snapshot",
                ));
            }
            Ok(SeerrRequestReadScope::Global)
        }
        None => {
            if crate::auth::extract_session_cookie(headers).is_some() {
                return Err(unauth_response());
            }
            Ok(SeerrRequestReadScope::Global)
        }
    }
}

fn record_matches_exact_user_id(row: &Value, expected_uid: &str) -> bool {
    let Some(obj) = row.as_object() else {
        return false;
    };
    let mut found_owner = false;
    for key in ["user_id", "requested_by_user_id"] {
        if let Some(val) = obj.get(key) {
            if val.is_null() {
                continue;
            }
            let Some(s) = val.as_str() else {
                return false;
            };
            if s.is_empty() || s != expected_uid {
                return false;
            }
            found_owner = true;
        }
    }
    found_owner
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RequestListSort {
    Added,
    Modified,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SortDirection {
    Asc,
    Desc,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RequestMediaTypeFilter {
    All,
    Movie,
    Tv,
}

struct ValidatedSeerrRequest {
    value: Value,
    id: String,
    created_at: chrono::DateTime<chrono::Utc>,
    updated_at: chrono::DateTime<chrono::Utc>,
}

fn parse_native_timestamp(
    val: Option<&Value>,
    err: &'static str,
) -> std::result::Result<Option<chrono::DateTime<chrono::Utc>>, &'static str> {
    match val {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return Err(err);
            }
            chrono::DateTime::parse_from_rfc3339(trimmed)
                .map(|dt| Some(dt.with_timezone(&chrono::Utc)))
                .map_err(|_| err)
        }
        Some(_) => Err(err),
    }
}

fn sort_validated_seerr_requests(
    entries: &mut [ValidatedSeerrRequest],
    sort: RequestListSort,
    direction: SortDirection,
) {
    entries.sort_by(|a, b| {
        let primary = match sort {
            RequestListSort::Added => a.created_at.cmp(&b.created_at),
            RequestListSort::Modified => a
                .updated_at
                .cmp(&b.updated_at)
                .then_with(|| a.created_at.cmp(&b.created_at)),
        };
        let ordered = match direction {
            SortDirection::Asc => primary,
            SortDirection::Desc => primary.reverse(),
        };
        ordered.then_with(|| a.id.cmp(&b.id))
    });
}

async fn load_validated_seerr_request_entries(
    st: &WebAppState,
    scope: SeerrRequestReadScope<'_>,
) -> std::result::Result<Vec<ValidatedSeerrRequest>, Response> {
    let raw = match scope {
        SeerrRequestReadScope::UserSession(user_id) => {
            match st.control.seerr_compat_user_request_snapshot(user_id).await {
                Ok(v) => v,
                Err(e) => return Err(seerr_err_response(&e)),
            }
        }
        SeerrRequestReadScope::Global => match st.control.seerr_compat_request_snapshot().await {
            Ok(v) => v,
            Err(e) => return Err(seerr_err_response(&e)),
        },
    };
    let rows: Vec<Value> = match raw {
        Value::Array(arr) => arr,
        other => match other
            .get("requests")
            .or_else(|| other.get("results"))
            .or_else(|| other.get("items"))
            .and_then(Value::as_array)
        {
            Some(arr) => arr.clone(),
            None => return Err(unmappable_list_response("reply has no request array")),
        },
    };

    if let SeerrRequestReadScope::UserSession(expected_uid) = scope {
        if rows
            .iter()
            .any(|row| !record_matches_exact_user_id(row, expected_uid))
        {
            tracing::warn!("seerr compat user request snapshot failed ownership validation");
            return Err(unmappable_list_response("record owner mismatch"));
        }
    }

    // Every record is validated before filtering, lookup, or counting so a corrupt or
    // duplicate-ID row fails closed across all request read endpoints.
    let mut mapped: Vec<ValidatedSeerrRequest> = Vec::with_capacity(rows.len());
    let mut seen_ids: std::collections::HashSet<String> =
        std::collections::HashSet::with_capacity(rows.len());
    for (index, row) in rows.iter().enumerate() {
        match seerr_request_from_record(row) {
            Ok(Some(req)) => {
                let id = match canonical_mapped_request_id(&req) {
                    Ok(id) => id,
                    Err(reason) => {
                        tracing::warn!(
                            index,
                            reason,
                            "seerr compat request snapshot contains an unmappable request id"
                        );
                        return Err(unmappable_list_response(reason));
                    }
                };
                if !seen_ids.insert(id.clone()) {
                    tracing::warn!(
                        index,
                        "seerr compat request snapshot contains duplicate mapped request id"
                    );
                    return Err(unmappable_list_response("duplicate mapped request id"));
                }
                let created_at = match parse_native_timestamp(
                    row.get("created_at").or_else(|| row.get("createdAt")),
                    "record has an invalid creation time",
                ) {
                    Ok(Some(ts)) => ts,
                    Ok(None) => {
                        return Err(unmappable_list_response("record has no creation time"))
                    }
                    Err(reason) => return Err(unmappable_list_response(reason)),
                };
                let updated_at = match parse_native_timestamp(
                    row.get("updated_at").or_else(|| row.get("updatedAt")),
                    "record has an invalid update time",
                ) {
                    Ok(Some(ts)) => ts,
                    Ok(None) => created_at,
                    Err(reason) => return Err(unmappable_list_response(reason)),
                };
                mapped.push(ValidatedSeerrRequest {
                    value: req,
                    id,
                    created_at,
                    updated_at,
                });
            }
            Ok(None) => {}
            Err(reason) => {
                tracing::warn!(
                    index,
                    reason,
                    "seerr compat request list contains an unmappable request record"
                );
                return Err(unmappable_list_response(reason));
            }
        }
    }
    Ok(mapped)
}

async fn seerr_requests_list(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    principal_ext: Option<Extension<Option<AuthPrincipal>>>,
    headers: HeaderMap,
    Query(raw_pairs): Query<Vec<(String, String)>>,
) -> Response {
    let mut raw_params = std::collections::BTreeMap::new();
    let mut has_duplicate_param = false;
    for (k, v) in raw_pairs {
        if raw_params.insert(k, v).is_some() {
            has_duplicate_param = true;
        }
    }

    let eff_cfg = effective_web_config(&st, eff_cfg_ext.as_ref());
    let principal = principal_ext.as_ref().and_then(|Extension(p)| p.as_ref());
    let scope = match resolve_seerr_read_scope(eff_cfg, principal, &headers, &raw_params) {
        Ok(scope) => scope,
        Err(resp) => return resp,
    };
    if has_duplicate_param {
        return json_err(StatusCode::BAD_REQUEST, "duplicate query parameter");
    }
    if let Err(resp) = reject_unexpected_query_params(
        &raw_params,
        &[
            "take",
            "skip",
            "sort",
            "sortDirection",
            "filter",
            "mediaType",
            "apikey",
        ],
    ) {
        return resp;
    }

    let take = match raw_params.get("take") {
        Some(raw) => match raw.parse::<usize>() {
            Ok(n) => n.clamp(1, 50),
            Err(_) => return json_err(StatusCode::BAD_REQUEST, "invalid 'take' parameter"),
        },
        None => 20,
    };
    let skip = match raw_params.get("skip") {
        Some(raw) => match raw.parse::<usize>() {
            Ok(n) => n,
            Err(_) => return json_err(StatusCode::BAD_REQUEST, "invalid 'skip' parameter"),
        },
        None => 0,
    };
    let filter = match raw_params.get("filter") {
        Some(raw) => {
            let v = raw.trim().to_ascii_lowercase();
            if !matches!(
                v.as_str(),
                "all"
                    | "pending"
                    | "approved"
                    | "processing"
                    | "available"
                    | "unavailable"
                    | "failed"
            ) {
                return json_err(
                    StatusCode::BAD_REQUEST,
                    format!("invalid requests filter '{v}'"),
                );
            }
            v
        }
        None => "all".to_string(),
    };
    let sort = match raw_params.get("sort") {
        Some(raw) => match raw.trim().to_ascii_lowercase().as_str() {
            "added" => RequestListSort::Added,
            "modified" => RequestListSort::Modified,
            _ => return json_err(StatusCode::BAD_REQUEST, "invalid 'sort' parameter"),
        },
        None => RequestListSort::Added,
    };
    let sort_direction = match raw_params.get("sortDirection") {
        Some(raw) => match raw.trim().to_ascii_lowercase().as_str() {
            "asc" => SortDirection::Asc,
            "desc" => SortDirection::Desc,
            _ => return json_err(StatusCode::BAD_REQUEST, "invalid 'sortDirection' parameter"),
        },
        None => SortDirection::Desc,
    };
    let media_type = match raw_params.get("mediaType") {
        Some(raw) => match raw.trim().to_ascii_lowercase().as_str() {
            "all" => RequestMediaTypeFilter::All,
            "movie" => RequestMediaTypeFilter::Movie,
            "tv" => RequestMediaTypeFilter::Tv,
            _ => return json_err(StatusCode::BAD_REQUEST, "invalid 'mediaType' parameter"),
        },
        None => RequestMediaTypeFilter::All,
    };

    let mut entries = match load_validated_seerr_request_entries(&st, scope).await {
        Ok(reqs) => reqs,
        Err(resp) => return resp,
    };
    let numeric_id_map =
        if matches!(scope, SeerrRequestReadScope::Global) && eff_cfg.seerr_compat_numeric_ids {
            match load_validated_numeric_id_map(&st, &entries).await {
                Ok(map) => Some(map),
                Err(resp) => return resp,
            }
        } else {
            None
        };
    entries.retain(|entry| {
        request_matches_filter(&entry.value, &filter)
            && request_matches_media_type(&entry.value, media_type)
    });
    sort_validated_seerr_requests(&mut entries, sort, sort_direction);

    let total = entries.len();
    let pages = total.div_ceil(take).max(1);
    let page = (skip / take) + 1;
    let slice: Vec<Value> = entries
        .into_iter()
        .skip(skip)
        .take(take)
        .map(|mut entry| {
            if let Some(ref id_map) = numeric_id_map {
                if let Some(&num_id) = id_map.get(&entry.id) {
                    entry.value["id"] = json!(num_id);
                }
            }
            entry.value
        })
        .collect();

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

async fn seerr_requests_count(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    principal_ext: Option<Extension<Option<AuthPrincipal>>>,
    headers: HeaderMap,
    Query(raw_params): Query<std::collections::BTreeMap<String, String>>,
) -> Response {
    let eff_cfg = effective_web_config(&st, eff_cfg_ext.as_ref());
    let principal = principal_ext.as_ref().and_then(|Extension(p)| p.as_ref());
    let scope = match resolve_seerr_read_scope(eff_cfg, principal, &headers, &raw_params) {
        Ok(scope) => scope,
        Err(resp) => return resp,
    };
    if let Err(resp) = reject_unexpected_query_params(&raw_params, &["apikey"]) {
        return resp;
    }
    let entries = match load_validated_seerr_request_entries(&st, scope).await {
        Ok(reqs) => reqs,
        Err(resp) => return resp,
    };
    if matches!(scope, SeerrRequestReadScope::Global) && eff_cfg.seerr_compat_numeric_ids {
        if let Err(resp) = load_validated_numeric_id_map(&st, &entries).await {
            return resp;
        }
    }

    let mut total: usize = 0;
    let mut movie: usize = 0;
    let mut tv: usize = 0;
    let mut pending: usize = 0;
    let mut approved: usize = 0;
    let mut declined: usize = 0;
    let mut processing: usize = 0;
    let mut available: usize = 0;
    let mut completed: usize = 0;

    for entry in &entries {
        let req = &entry.value;
        total += 1;
        match req["type"].as_str() {
            Some("movie") => movie += 1,
            Some("tv") => tv += 1,
            _ => {}
        }
        let status = req["status"].as_i64();
        let media_status = req["media"]["status"].as_i64();
        match status {
            Some(1) => pending += 1,
            Some(2) => {
                approved += 1;
                if media_status == Some(5) {
                    available += 1;
                } else {
                    processing += 1;
                }
            }
            Some(3) => declined += 1,
            Some(5) => completed += 1,
            _ => {}
        }
    }

    Json(json!({
        "total": total,
        "movie": movie,
        "tv": tv,
        "pending": pending,
        "approved": approved,
        "declined": declined,
        "processing": processing,
        "available": available,
        "completed": completed,
    }))
    .into_response()
}

async fn seerr_request_detail(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    principal_ext: Option<Extension<Option<AuthPrincipal>>>,
    headers: HeaderMap,
    AxumPath(request_id): AxumPath<String>,
    Query(raw_params): Query<std::collections::BTreeMap<String, String>>,
) -> Response {
    let eff_cfg = effective_web_config(&st, eff_cfg_ext.as_ref());
    let principal = principal_ext.as_ref().and_then(|Extension(p)| p.as_ref());
    let scope = match resolve_seerr_read_scope(eff_cfg, principal, &headers, &raw_params) {
        Ok(scope) => scope,
        Err(resp) => return resp,
    };
    if let Err(resp) = reject_unexpected_query_params(&raw_params, &["apikey"]) {
        return resp;
    }
    let use_numeric =
        matches!(scope, SeerrRequestReadScope::Global) && eff_cfg.seerr_compat_numeric_ids;
    if use_numeric {
        let target_num_id = match parse_canonical_numeric_request_id(&request_id) {
            Ok(id) => id,
            Err(resp) => return resp,
        };
        let entries = match load_validated_seerr_request_entries(&st, scope).await {
            Ok(reqs) => reqs,
            Err(resp) => return resp,
        };
        let id_map = match load_validated_numeric_id_map(&st, &entries).await {
            Ok(map) => map,
            Err(resp) => return resp,
        };
        match entries
            .into_iter()
            .find(|entry| id_map.get(&entry.id) == Some(&target_num_id))
        {
            Some(mut entry) => {
                entry.value["id"] = json!(target_num_id);
                Json(entry.value).into_response()
            }
            None => json_err(StatusCode::NOT_FOUND, "request not found"),
        }
    } else {
        let target_id = match validate_request_id(&request_id) {
            Ok(id) => id,
            Err(resp) => return resp,
        };
        let entries = match load_validated_seerr_request_entries(&st, scope).await {
            Ok(reqs) => reqs,
            Err(resp) => return resp,
        };
        match entries.into_iter().find(|entry| entry.id == target_id) {
            Some(entry) => Json(entry.value).into_response(),
            None => json_err(StatusCode::NOT_FOUND, "request not found"),
        }
    }
}

fn validate_decision_body(body: &Bytes) -> std::result::Result<(), Response> {
    if body.is_empty() {
        return Ok(());
    }
    let val = parse_optional_json_body(body)?;
    let Some(obj) = val.as_object() else {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "request body must be an empty JSON object",
        ));
    };
    if !obj.is_empty() {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "unexpected fields in request decision body",
        ));
    }
    Ok(())
}

fn unmappable_decision_response(reason: &str) -> Response {
    let msg = format!("request decision outcome unconfirmed ({reason})");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({ "message": msg, "error": msg })),
    )
        .into_response()
}

fn require_seerr_decision_admin(
    eff_cfg: &WebConfig,
    principal: Option<&AuthPrincipal>,
    headers: &HeaderMap,
) -> std::result::Result<(), Response> {
    let Some(p) = principal else {
        return Err(json_err(
            StatusCode::FORBIDDEN,
            "forbidden: admin_token principal required",
        ));
    };
    if p.kind != "admin_token" || !p.is_admin {
        return Err(json_err(
            StatusCode::FORBIDDEN,
            "forbidden: admin_token principal required",
        ));
    }
    if crate::auth::extract_session_cookie(headers).is_some() {
        return Err(json_err(
            StatusCode::FORBIDDEN,
            "forbidden: mixed session and token credentials are not permitted",
        ));
    }
    let Some(expected_admin_token) = has_non_empty_secret(&eff_cfg.auth_token) else {
        return Err(json_err(
            StatusCode::FORBIDDEN,
            "forbidden: admin_token principal required",
        ));
    };
    let mut auth_headers = headers.get_all(header::AUTHORIZATION).iter();
    let Some(auth_hdr) = auth_headers.next() else {
        return Err(json_err(
            StatusCode::FORBIDDEN,
            "forbidden: admin_token principal required",
        ));
    };
    if auth_headers.next().is_some() {
        return Err(json_err(
            StatusCode::FORBIDDEN,
            "forbidden: duplicate Authorization header",
        ));
    }
    let Some(bearer_tok) = auth_hdr
        .to_str()
        .ok()
        .and_then(|s| s.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Err(json_err(
            StatusCode::FORBIDDEN,
            "forbidden: admin_token principal required",
        ));
    };
    if SecretString::new(bearer_tok.to_string()) != *expected_admin_token {
        return Err(json_err(
            StatusCode::FORBIDDEN,
            "forbidden: admin_token principal required",
        ));
    }
    Ok(())
}

enum RequestTargetId {
    Native(String),
    Numeric(u64),
}

async fn resolve_global_target_entry(
    st: &WebAppState,
    target: &RequestTargetId,
) -> std::result::Result<Option<(String, Value)>, Response> {
    let entries = load_validated_seerr_request_entries(st, SeerrRequestReadScope::Global).await?;
    match target {
        RequestTargetId::Native(native_id) => Ok(entries
            .into_iter()
            .find(|entry| entry.id == *native_id)
            .map(|entry| (entry.id, entry.value))),
        RequestTargetId::Numeric(num_id) => {
            let id_map = load_validated_numeric_id_map(st, &entries).await?;
            Ok(entries
                .into_iter()
                .find(|entry| id_map.get(&entry.id) == Some(num_id))
                .map(|mut entry| {
                    entry.value["id"] = json!(*num_id);
                    (entry.id, entry.value)
                }))
        }
    }
}

async fn seerr_request_decision(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    principal_ext: Option<Extension<Option<AuthPrincipal>>>,
    headers: HeaderMap,
    AxumPath((request_id, status)): AxumPath<(String, String)>,
    Query(raw_params): Query<std::collections::BTreeMap<String, String>>,
    body: Bytes,
) -> Response {
    let eff_cfg = effective_web_config(&st, eff_cfg_ext.as_ref());
    if !eff_cfg.enable_seerr_compat {
        return StatusCode::NOT_FOUND.into_response();
    }
    let principal = principal_ext.as_ref().and_then(|Extension(p)| p.as_ref());
    if let Err(resp) = require_seerr_decision_admin(eff_cfg, principal, &headers) {
        return resp;
    }

    if let Err(resp) = reject_unexpected_query_params(&raw_params, &["apikey"]) {
        return resp;
    }
    let target_id = if eff_cfg.seerr_compat_numeric_ids {
        RequestTargetId::Numeric(match parse_canonical_numeric_request_id(&request_id) {
            Ok(id) => id,
            Err(resp) => return resp,
        })
    } else {
        RequestTargetId::Native(match validate_request_id(&request_id) {
            Ok(id) => id.to_string(),
            Err(resp) => return resp,
        })
    };
    let decision = match status.as_str() {
        "approve" => "approve",
        "decline" => "decline",
        _ => {
            return json_err(
                StatusCode::BAD_REQUEST,
                "invalid request decision; expected 'approve' or 'decline'",
            );
        }
    };
    if let Err(resp) = validate_decision_body(&body) {
        return resp;
    }

    let Some((native_id, existing)) = (match resolve_global_target_entry(&st, &target_id).await {
        Ok(found) => found,
        Err(resp) => return resp,
    }) else {
        return json_err(StatusCode::NOT_FOUND, "request not found");
    };

    let expected_status_code = if decision == "approve" { 2 } else { 3 };
    let current_status = existing["status"].as_i64();
    if current_status == Some(expected_status_code) {
        return (StatusCode::OK, Json(existing)).into_response();
    }
    if current_status != Some(1) {
        return json_err(
            StatusCode::CONFLICT,
            format!("request cannot be {decision}d in its current state"),
        );
    }

    let decision_val = match match decision {
        "approve" => st.control.approve_request(&native_id).await,
        "decline" => st.control.decline_request(&native_id).await,
        _ => unreachable!(),
    } {
        Ok(v) => v,
        Err(MonarrError::Policy(msg)) => {
            let Some((refreshed_native_id, current)) =
                (match resolve_global_target_entry(&st, &target_id).await {
                    Ok(found) => found,
                    Err(resp) => return resp,
                })
            else {
                return json_err(StatusCode::NOT_FOUND, "request not found");
            };
            if refreshed_native_id != native_id {
                return unmappable_decision_response(
                    "target request identity changed during conflict readback",
                );
            }
            if current["status"].as_i64() == Some(expected_status_code) {
                return (StatusCode::OK, Json(current)).into_response();
            }
            return json_err(StatusCode::CONFLICT, msg);
        }
        Err(e) => return seerr_err_response(&e),
    };

    match seerr_request_from_record(&decision_val) {
        Ok(Some(mapped_decision)) => {
            if canonical_mapped_request_id(&mapped_decision)
                .ok()
                .as_deref()
                != Some(native_id.as_str())
            {
                return unmappable_decision_response("decision reply id differs from target");
            }
            if mapped_decision["status"].as_i64() != Some(expected_status_code) {
                return unmappable_decision_response("decision reply status does not match action");
            }
        }
        Ok(None) => return unmappable_decision_response("decision reply is not a Seerr request"),
        Err(reason) => return unmappable_decision_response(reason),
    }

    let Some((readback_native_id, projected)) =
        (match resolve_global_target_entry(&st, &target_id).await {
            Ok(found) => found,
            Err(resp) => return resp,
        })
    else {
        return unmappable_decision_response("request missing from readback after decision");
    };
    if readback_native_id != native_id {
        return unmappable_decision_response("readback native id differs from target");
    }
    if projected["status"].as_i64() != Some(expected_status_code) {
        return unmappable_decision_response("readback status does not match decision");
    }
    (StatusCode::OK, Json(projected)).into_response()
}

fn request_season_number(value: &Value) -> Option<i32> {
    value.as_u64().and_then(|n| i32::try_from(n).ok())
}

// The native Seerr service advertises server 0 with no tags. Clients can
// echo those defaults without requesting a change. Inspect both spellings
// so a null or default value cannot hide an override in the other field.
fn has_request_create_overrides(body: &Value) -> std::result::Result<bool, &'static str> {
    let supplied = |key: &str| body.get(key).filter(|v| !v.is_null());
    let mut requested = false;
    for root in ["rootFolder", "root_path"].into_iter().filter_map(supplied) {
        let path = root
            .as_str()
            .ok_or("invalid 'rootFolder' field; expected string")?
            .trim();
        if path.is_empty()
            || path.len() > 512
            || path.chars().any(char::is_control)
            || path.split(['/', '\\']).any(|seg| seg == "..")
        {
            return Err("invalid 'rootFolder' path override");
        }
        requested = true;
    }
    for profile in ["profileId", "profile_id"].into_iter().filter_map(supplied) {
        if profile.as_i64().is_none_or(|id| id <= 0) {
            return Err("invalid 'profileId'; expected positive integer");
        }
        requested = true;
    }
    for server in ["serverId", "server_id"].into_iter().filter_map(supplied) {
        let id = server
            .as_i64()
            .filter(|&id| id >= 0)
            .ok_or("invalid 'serverId'; expected non-negative integer")?;
        requested |= id != 0;
    }
    if let Some(tags) = supplied("tags") {
        let tags = tags
            .as_array()
            .ok_or("invalid 'tags' field; expected array of positive integers")?;
        if tags.len() > 64 {
            return Err("too many tags (max 64)");
        }
        if !tags.iter().all(|tag| tag.as_i64().is_some_and(|id| id > 0)) {
            return Err("tags must contain only positive integers");
        }
        requested |= !tags.is_empty();
    }
    Ok(requested)
}

async fn seerr_request_submit(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    principal_ext: Option<Extension<Option<AuthPrincipal>>>,
    headers: HeaderMap,
    Query(raw_params): Query<std::collections::BTreeMap<String, String>>,
    Json(mut body): Json<Value>,
) -> Response {
    let eff_cfg = effective_web_config(&st, eff_cfg_ext.as_ref());
    let principal = principal_ext.as_ref().and_then(|Extension(p)| p.as_ref());
    // A created record must have the same owner and identifier that the
    // caller will see in the request list, even for an administrator session.
    let scope = match resolve_seerr_read_scope(eff_cfg, principal, &headers, &raw_params) {
        Ok(scope) => scope,
        Err(resp) => return resp,
    };
    let idempotency_key = match crate::auth::normalize_idempotency_key(&headers, &mut body) {
        Ok(k) => k,
        Err(resp) => return resp,
    };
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
                    || t.split(',').all(|p| {
                        p.trim()
                            .parse::<u64>()
                            .is_ok_and(|n| i32::try_from(n).is_ok())
                    })
            }
            Value::Array(arr) => arr.iter().all(|v| request_season_number(v).is_some()),
            _ => false,
        };
        if !valid_seasons {
            return json_err(
                StatusCode::BAD_REQUEST,
                "Use 'all' or whole season numbers starting at 0 for specials.",
            );
        }
    }

    let has_override = match has_request_create_overrides(&body) {
        Ok(value) => value,
        Err(message) => return json_err(StatusCode::BAD_REQUEST, message),
    };
    if has_override {
        if !v1_extended::is_privileged_actor(
            eff_cfg,
            principal,
            &headers,
            v1_extended::PERM_MANAGE_REQUESTS_BIT,
        ) {
            return json_err(
                StatusCode::FORBIDDEN,
                "forbidden: request override fields require manager or admin permission",
            );
        }
        // The create path applies configured rules only. Never reserve a
        // request with different settings from the ones the caller selected.
        return seerr_err_response(&MonarrError::Parse(
            "No request was created. Remove custom folder, profile, server or tag settings and try again."
                .into(),
        ));
    }

    let mut payload = json!({
        "mediaType": media_type,
        "mediaId": media_id,
        "seasons": body.get("seasons").cloned().unwrap_or(Value::Null),
        "is4k": body.get("is4k").or_else(|| body.get("is_4k")).and_then(Value::as_bool).unwrap_or(false),
    });
    if let Some(key) = idempotency_key {
        payload["idempotency_key"] = json!(key);
    }

    let result = match scope {
        SeerrRequestReadScope::UserSession(uid) => {
            st.control
                .seerr_submit_compat_user_request(uid, payload)
                .await
        }
        SeerrRequestReadScope::Global => {
            payload["__action"] = json!("seerr_compat_request");
            st.control.submit_request(payload).await
        }
    };
    match result {
        Ok(v) if matches!(scope, SeerrRequestReadScope::UserSession(uid) if !record_matches_exact_user_id(&v, uid)) => {
            unmappable_created_response("request ownership could not be verified")
        }
        Ok(v) => match map_created_request_to_seerr(&v, &media_type, media_id) {
            Ok(mut out) => {
                if matches!(scope, SeerrRequestReadScope::Global)
                    && eff_cfg.seerr_compat_numeric_ids
                {
                    let native_id = match canonical_mapped_request_id(&out) {
                        Ok(id) => id,
                        Err(reason) => return unmappable_created_response(reason),
                    };
                    let raw_map = match st.control.seerr_compat_request_ids().await {
                        Ok(map) => map,
                        Err(e) => return seerr_err_response(&e),
                    };
                    let id_map = match validate_numeric_id_map(raw_map, &[]) {
                        Ok(map) => map,
                        Err(reason) => return unmappable_created_response(reason),
                    };
                    let Some(&num_id) = id_map.get(&native_id) else {
                        return unmappable_created_response("missing numeric request id mapping");
                    };
                    out["id"] = json!(num_id);
                }
                (StatusCode::CREATED, Json(out)).into_response()
            }
            Err(reason) => {
                tracing::warn!(
                    media_type = %media_type,
                    media_id,
                    reason,
                    "seerr compat submission returned an unmappable request record"
                );
                unmappable_created_response(reason)
            }
        },
        Err(e) => seerr_err_response(&e),
    }
}

/// Maps the record returned by the create path through the same validation as the list.
///
/// The response must describe the persisted request the client submitted. A reply the list
/// would refuse or omit, or one whose kind or TMDB identity differs from the submission, is
/// refused instead of being reported as created.
fn map_created_request_to_seerr(
    r: &Value,
    media_type: &str,
    media_id: u64,
) -> std::result::Result<Value, &'static str> {
    let mapped =
        seerr_request_from_record(r)?.ok_or("reply is not a movie or TV request with a TMDB id")?;
    if mapped["type"].as_str() != Some(media_type) {
        return Err("reply media kind differs from the submission");
    }
    if mapped["media"]["tmdbId"].as_u64() != Some(media_id) {
        return Err("reply TMDB id differs from the submission");
    }
    Ok(mapped)
}

/// The stored list cannot be reported truthfully, so no partial page is returned.
fn unmappable_list_response(reason: &str) -> Response {
    let msg = format!("request list refused because a stored request is unmappable ({reason})");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({ "message": msg, "error": msg })),
    )
        .into_response()
}

/// The submission may have been persisted, so the client is told to read back before retrying.
fn unmappable_created_response(reason: &str) -> Response {
    let msg = format!(
        "request outcome unconfirmed ({reason}); list requests before retrying this submission"
    );
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({ "message": msg, "error": msg })),
    )
        .into_response()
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
    copy_camel(obj, "credit_id", "creditId");
    copy_camel(obj, "genre_ids", "genreIds");
    copy_camel(obj, "episode_count", "episodeCount");
    copy_camel(obj, "origin_country", "originCountry");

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

fn parse_positive_tmdb_value(
    v: Option<&Value>,
    err: &'static str,
) -> std::result::Result<Option<u64>, &'static str> {
    match v {
        None | Some(Value::Null) => Ok(None),
        Some(val) => val.as_u64().filter(|&id| id > 0).map(Some).ok_or(err),
    }
}

fn parse_external_tmdb_id(v: Option<&Value>) -> std::result::Result<Option<u64>, &'static str> {
    match v {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => {
            if let Some(raw) = s.trim().strip_prefix("tmdb:") {
                raw.parse::<u64>()
                    .ok()
                    .filter(|&id| id > 0)
                    .map(Some)
                    .ok_or("record has an invalid tmdb external_id")
            } else {
                Ok(None)
            }
        }
        _ => Err("record has a non-string external_id"),
    }
}

fn request_tmdb_id(r: &Value) -> std::result::Result<Option<u64>, &'static str> {
    let direct = parse_positive_tmdb_value(r.get("tmdb_id"), "record has an invalid tmdb_id")?;
    let external = parse_external_tmdb_id(r.get("external_id"))?;
    let media = parse_positive_tmdb_value(
        r.pointer("/media/tmdbId"),
        "record has an invalid media.tmdbId",
    )?;
    let mut resolved: Option<u64> = None;
    for candidate in [direct, external, media].into_iter().flatten() {
        if let Some(prev) = resolved {
            if prev != candidate {
                return Err("record has conflicting tmdb ids");
            }
        } else {
            resolved = Some(candidate);
        }
    }
    Ok(resolved)
}

fn status_pair_consistent(status: &str, media_status: &str) -> bool {
    match status {
        "pending" => media_status == "pending",
        "approved" | "processing" => matches!(
            media_status,
            "pending" | "approved" | "processing" | "partially_available" | "available"
        ),
        "partially_available" => matches!(media_status, "partially_available" | "available"),
        "available" => media_status == "available",
        "declined" => matches!(media_status, "declined" | "pending"),
        "failed" => matches!(media_status, "failed" | "pending"),
        _ => false,
    }
}

/// Seerr request status code for a persisted request state.
fn seerr_request_status_code(state: &str) -> Option<i64> {
    match state {
        "pending" => Some(1),
        "approved" | "processing" | "partially_available" | "available" => Some(2),
        "declined" => Some(3),
        "failed" => Some(4),
        _ => None,
    }
}

/// Seerr media status code for a persisted media state. Seerr has no declined or failed media
/// state, so those report unknown and the request status carries the outcome.
fn seerr_media_status_code(state: &str) -> Option<i64> {
    match state {
        "available" => Some(5),
        "partially_available" => Some(4),
        "approved" | "processing" => Some(3),
        "pending" => Some(2),
        "declined" | "failed" => Some(1),
        _ => None,
    }
}

fn request_matches_filter(req: &Value, filter: &str) -> bool {
    let status = req["status"].as_i64();
    let media_status = req["media"]["status"].as_i64();
    match filter {
        "pending" => status == Some(1),
        "approved" => status == Some(2),
        "processing" => status == Some(2) && media_status == Some(3),
        "available" => media_status == Some(5),
        "unavailable" => media_status != Some(5),
        "failed" => status == Some(4),
        _ => true,
    }
}

fn request_matches_media_type(req: &Value, media_type: RequestMediaTypeFilter) -> bool {
    match media_type {
        RequestMediaTypeFilter::All => true,
        RequestMediaTypeFilter::Movie => req["type"].as_str() == Some("movie"),
        RequestMediaTypeFilter::Tv => req["type"].as_str() == Some("tv"),
    }
}

/// Maps one persisted request record to its Seerr shape without inventing any field.
///
/// `Err` marks a record missing a persisted fact such as its ID, kind, request or media state
/// or creation time, so callers must fail rather than report it. `Ok(None)` marks a well formed
/// record Seerr cannot represent, which is a native kind other than movie or TV or a request
/// without a TMDB identity.
fn seerr_request_from_record(r: &Value) -> std::result::Result<Option<Value>, &'static str> {
    let obj = r.as_object().ok_or("record is not an object")?;
    let id = obj
        .get("id")
        .filter(|v| match v {
            Value::String(s) => !s.trim().is_empty(),
            Value::Number(n) => n.as_u64().is_some_and(|id| id > 0),
            _ => false,
        })
        .ok_or("record has no persisted request id")?;
    let normalized_opt_str = |v: Option<&Value>,
                              err: &'static str|
     -> std::result::Result<Option<String>, &'static str> {
        match v {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(s)) => {
                let t = s.trim().to_ascii_lowercase();
                if t.is_empty() {
                    Err(err)
                } else {
                    Ok(Some(t))
                }
            }
            _ => Err(err),
        }
    };
    let kind_field = normalized_opt_str(obj.get("kind"), "record has an invalid media kind")?;
    let type_field = normalized_opt_str(obj.get("type"), "record has an invalid media type")?;
    let media_type_field = normalized_opt_str(
        r.pointer("/media/mediaType"),
        "record has an invalid media.mediaType",
    )?;
    let kind = kind_field
        .or_else(|| type_field.clone())
        .ok_or("record has no media kind")?;
    if type_field.as_deref().is_some_and(|t| t != kind)
        || media_type_field.as_deref().is_some_and(|m| m != kind)
    {
        return Err("record has conflicting media kinds");
    }
    let state = |key: &str| {
        obj.get(key)
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
    };
    let req_status = state("status").ok_or("record has a missing or unknown request state")?;
    let req_status_code = seerr_request_status_code(&req_status)
        .ok_or("record has a missing or unknown request state")?;
    let media_status =
        state("media_status").ok_or("record has a missing or unknown media state")?;
    let media_status_code = seerr_media_status_code(&media_status)
        .ok_or("record has a missing or unknown media state")?;
    if !status_pair_consistent(&req_status, &media_status) {
        return Err("record has inconsistent request and media states");
    }
    if let Some(ms) = r.pointer("/media/status").filter(|v| !v.is_null()) {
        if ms.as_i64() != Some(media_status_code) {
            return Err("record has conflicting media.status");
        }
    }
    let created_at = obj
        .get("created_at")
        .or_else(|| obj.get("createdAt"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or("record has no creation time")?;
    chrono::DateTime::parse_from_rfc3339(created_at.trim())
        .map_err(|_| "record has an invalid creation time")?;
    if let Some(updated_val) = obj.get("updated_at").or_else(|| obj.get("updatedAt")) {
        if !updated_val.is_null() {
            let updated_str = updated_val
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or("record has an invalid update time")?;
            chrono::DateTime::parse_from_rfc3339(updated_str)
                .map_err(|_| "record has an invalid update time")?;
        }
    }

    if kind != "movie" && kind != "tv" {
        return if serde_json::from_value::<MediaKind>(Value::String(kind)).is_ok() {
            Ok(None)
        } else {
            Err("record has an unknown media kind")
        };
    }
    let Some(tmdb_id) = request_tmdb_id(r)? else {
        return Ok(None);
    };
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

    let is_4k = match obj.get("is_4k") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        _ => return Err("record has a non-boolean is_4k"),
    };

    let mut out = json!({
        "id": id,
        "status": req_status_code,
        "type": kind,
        "is4k": is_4k,
        "createdAt": created_at,
        "seasons": seasons,
        "media": media,
    });
    if let Some(out_obj) = out.as_object_mut() {
        let profile_id = obj
            .get("profile_id")
            .or_else(|| obj.get("profileId"))
            .and_then(Value::as_i64)
            .or_else(|| {
                obj.get("quality_profile")
                    .and_then(Value::as_str)
                    .and_then(|s| s.strip_prefix("profile:"))
                    .and_then(|n| n.parse::<i64>().ok())
            });
        if let Some(pid) = profile_id {
            out_obj.insert("profileId".into(), json!(pid));
        }
        if let Some(rf) = obj
            .get("root_path")
            .or_else(|| obj.get("rootFolder"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            out_obj.insert("rootFolder".into(), json!(rf));
        }
        if let Some(sid) = obj
            .get("server_id")
            .or_else(|| obj.get("serverId"))
            .and_then(Value::as_i64)
        {
            out_obj.insert("serverId".into(), json!(sid));
        }
        if let Some(tags) = obj.get("tags").and_then(Value::as_array) {
            out_obj.insert("tags".into(), Value::Array(tags.clone()));
        }
    }
    Ok(Some(out))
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

    type LinkedAccountRow = (String, String, String, String, String);
    type JellyfinAccountRow = (String, String, String, String, bool, Option<String>);

    struct SeerrCompatTestControl {
        submitted: Mutex<Vec<Value>>,
        approved_calls: Mutex<Vec<String>>,
        declined_calls: Mutex<Vec<String>>,
        /// Replaces the default created record for `seerr_compat_request` when set.
        create_reply: Mutex<Option<Value>>,
        /// Replaces the default `list_requests` reply when set.
        list_reply: Mutex<Option<Value>>,
        tracking_reply: Mutex<Option<Value>>,
        /// Replaces `seerr_compat_user_request_snapshot` when set.
        user_rows_override: Mutex<Option<Vec<Value>>>,
        /// Replaces `seerr_compat_request_ids` reply when `seerr_compat_numeric_ids` is enabled.
        numeric_ids_reply:
            Mutex<std::result::Result<std::collections::HashMap<String, u64>, String>>,
        /// Optional override for `approve_request`/`decline_request` reply.
        decision_reply_override: Mutex<Option<Value>>,
        /// Optional policy conflict error message returned by `approve_request`/`decline_request`.
        decision_policy_error: Mutex<Option<String>>,
        /// Controls whether `ModuleId::Requests` is enabled for lost-access tests.
        requests_enabled: Mutex<bool>,
        /// Optional per-token overrides for `seerr_validate_session`.
        session_overrides: Mutex<std::collections::HashMap<String, Value>>,
        /// Optional per-user-id overrides for `seerr_compat_user_id`.
        compat_user_ids: Mutex<std::collections::HashMap<String, std::result::Result<u64, String>>>,
        /// Optional error override returned by `list_requests` for redaction tests.
        list_error_override: Mutex<Option<MonarrError>>,
        /// Recorded `delete_request` calls.
        deleted_calls: Mutex<Vec<String>>,
        /// Recorded `seerr_logout_session` calls.
        logout_calls: Mutex<Vec<String>>,
        /// Optional per-user request rows used when `user_rows_override` is unset.
        per_user_rows: Mutex<std::collections::HashMap<String, Vec<Value>>>,
        /// Optional override for `seerr_list_users`.
        users_override: Mutex<Option<Vec<Value>>>,
        /// Recorded `(user_id, patch)` calls to `seerr_update_user`.
        updated_users: Mutex<Vec<(String, Value)>>,
        /// Catalog items returned by `list_library`.
        library_items: Mutex<Vec<monarr_core::CatalogItem>>,
        /// Recorded `movie_exclusion_add` payloads.
        exclusions_added: Mutex<Vec<Value>>,
        /// Monotonic comment ID counter for `seerr_add_issue_comment`.
        comment_seq: Mutex<u64>,
        /// Simulated backend state for `ControlPlane::seerr_*` methods in web unit tests.
        deleted_issues: Mutex<std::collections::HashSet<String>>,
        comments_db: Mutex<std::collections::HashMap<String, Value>>,
        reset_tokens_db: Mutex<std::collections::HashMap<String, (String, i64, bool)>>,
        user_main_settings_db: Mutex<std::collections::HashMap<String, Map<String, Value>>>,
        user_notify_db: Mutex<std::collections::HashMap<String, Map<String, Value>>>,
        watchlists_db: Mutex<std::collections::HashMap<String, Vec<Value>>>,
        override_rules_db: Mutex<(u64, Vec<Value>)>,
        blocklist_db: Mutex<(u64, Vec<Value>)>,
        media_overrides_db: Mutex<std::collections::HashMap<String, i64>>,
        deleted_media_db: Mutex<std::collections::HashSet<String>>,
        /// Controls `runtime_mutations_locked` in `status_json`.
        runtime_mutations_locked: Mutex<bool>,
        /// Activity events returned by `activity_history`.
        activity_events: Mutex<Vec<Value>>,
        /// Native media file rows detached by `detach_catalog_item_files`.
        library_files: Mutex<Vec<Value>>,
        /// Optional forced error for `detach_catalog_item_files`.
        detach_error_override: Mutex<Option<MonarrError>>,
        /// Recorded `(resolved_item_id, is_4k)` calls to `detach_catalog_item_files`.
        detached_media_calls: Mutex<Vec<(String, Option<bool>)>>,
        /// Optional forced error returned by `seerr_request_password_reset`.
        reset_error_override: Mutex<Option<MonarrError>>,
        /// Simulated server-scoped linked accounts: `(user_id, provider, server_id, remote_uid, username)`.
        linked_accounts_db: Mutex<Vec<LinkedAccountRow>>,
        /// Recorded `(user_id, section, is_privileged, actor_is_admin)` settings writes.
        settings_updates: Mutex<Vec<(String, String, bool, bool)>>,
        /// Simulated Jellyfin credentials table: `(server_id, remote_uid, username, password, auto_create, user_id_opt)`.
        jellyfin_accounts_db: Mutex<Vec<JellyfinAccountRow>>,
    }

    impl SeerrCompatTestControl {
        fn new() -> Self {
            Self {
                submitted: Mutex::new(Vec::new()),
                approved_calls: Mutex::new(Vec::new()),
                declined_calls: Mutex::new(Vec::new()),
                create_reply: Mutex::new(None),
                list_reply: Mutex::new(None),
                tracking_reply: Mutex::new(None),
                user_rows_override: Mutex::new(None),
                numeric_ids_reply: Mutex::new(Ok(std::collections::HashMap::new())),
                decision_reply_override: Mutex::new(None),
                decision_policy_error: Mutex::new(None),
                requests_enabled: Mutex::new(true),
                session_overrides: Mutex::new(std::collections::HashMap::new()),
                compat_user_ids: Mutex::new(std::collections::HashMap::new()),
                list_error_override: Mutex::new(None),
                deleted_calls: Mutex::new(Vec::new()),
                logout_calls: Mutex::new(Vec::new()),
                per_user_rows: Mutex::new(std::collections::HashMap::new()),
                users_override: Mutex::new(None),
                updated_users: Mutex::new(Vec::new()),
                library_items: Mutex::new(Vec::new()),
                exclusions_added: Mutex::new(Vec::new()),
                comment_seq: Mutex::new(0),
                deleted_issues: Mutex::new(std::collections::HashSet::new()),
                comments_db: Mutex::new(std::collections::HashMap::new()),
                reset_tokens_db: Mutex::new(std::collections::HashMap::new()),
                user_main_settings_db: Mutex::new(std::collections::HashMap::new()),
                user_notify_db: Mutex::new(std::collections::HashMap::new()),
                watchlists_db: Mutex::new(std::collections::HashMap::new()),
                override_rules_db: Mutex::new((0, Vec::new())),
                blocklist_db: Mutex::new((0, Vec::new())),
                media_overrides_db: Mutex::new(std::collections::HashMap::new()),
                deleted_media_db: Mutex::new(std::collections::HashSet::new()),
                runtime_mutations_locked: Mutex::new(false),
                activity_events: Mutex::new(Vec::new()),
                library_files: Mutex::new(Vec::new()),
                detach_error_override: Mutex::new(None),
                detached_media_calls: Mutex::new(Vec::new()),
                reset_error_override: Mutex::new(None),
                linked_accounts_db: Mutex::new(Vec::new()),
                settings_updates: Mutex::new(Vec::new()),
                jellyfin_accounts_db: Mutex::new(Vec::new()),
            }
        }

        fn apply_decision(&self, request_id: &str, target_status: &str) -> Result<Value> {
            let mut guard = self.list_reply.lock().unwrap();
            let Some(Value::Array(ref mut rows)) = *guard else {
                return Err(MonarrError::NotFound(format!(
                    "request '{request_id}' not found"
                )));
            };
            let Some(row) = rows.iter_mut().find(|r| {
                r.get("id").and_then(Value::as_str) == Some(request_id)
                    || r.get("id")
                        .and_then(Value::as_u64)
                        .is_some_and(|n| n.to_string() == request_id)
            }) else {
                return Err(MonarrError::NotFound(format!(
                    "request '{request_id}' not found"
                )));
            };
            let cur = row.get("status").and_then(Value::as_str).unwrap_or("");
            if cur != "pending" {
                return Err(MonarrError::Policy(format!(
                    "request '{request_id}' cannot be {target_status} from status '{cur}'"
                )));
            }
            let obj = row.as_object_mut().unwrap();
            obj.insert("status".to_string(), json!(target_status));
            if target_status == "approved" {
                obj.insert("media_status".to_string(), json!("processing"));
                obj.insert("approved_by".to_string(), json!("admin"));
                obj.remove("declined_reason");
            } else {
                obj.insert("media_status".to_string(), json!("declined"));
            }
            Ok(row.clone())
        }
    }

    #[async_trait]
    impl ControlPlane for SeerrCompatTestControl {
        async fn status_json(&self) -> Result<Value> {
            let locked = *self.runtime_mutations_locked.lock().unwrap();
            Ok(json!({ "ok": true, "runtime_mutations_locked": locked }))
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

        async fn require_module_enabled(&self, id: ModuleId) -> Result<()> {
            if id == ModuleId::Requests && !*self.requests_enabled.lock().unwrap() {
                return Err(MonarrError::ModuleDisabled(id));
            }
            Ok(())
        }

        async fn request_tracking(&self) -> Result<Option<Value>> {
            Ok(self.tracking_reply.lock().unwrap().clone())
        }

        async fn metadata_lookup(
            &self,
            kind: &str,
            query: &str,
            year: Option<i32>,
        ) -> Result<Value> {
            let mut candidates = vec![json!({
                "kind":kind, "tmdb_id":550, "title":query, "year":year, "request_id":"private"
            })];
            if kind == "movie" && query.eq_ignore_ascii_case("disney") && year.is_none() {
                candidates.push(json!({"kind":"movie","tmdb_id":552,"title":"Disney on Ice"}));
            }
            Ok(json!({"candidates":candidates}))
        }

        async fn list_requests(&self) -> Result<Value> {
            if let Some(err) = self.list_error_override.lock().unwrap().take() {
                return Err(err);
            }
            let reply = self.list_reply.lock().unwrap().clone();
            if let Some(reply) = reply {
                return Ok(reply);
            }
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
            if req.get("__action").and_then(Value::as_str) == Some("retry_request") {
                let target_id = req
                    .get("request_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let mut guard = self.list_reply.lock().unwrap();
                if let Some(Value::Array(ref mut rows)) = *guard {
                    if let Some(row) = rows
                        .iter_mut()
                        .find(|r| r.get("id").and_then(Value::as_str) == Some(target_id))
                    {
                        if row.get("status").and_then(Value::as_str) == Some("failed") {
                            let obj = row.as_object_mut().unwrap();
                            obj.insert("status".to_string(), json!("approved"));
                            obj.insert("media_status".to_string(), json!("processing"));
                            obj.insert("updated_at".to_string(), json!("2026-12-12T00:00:00Z"));
                            return Ok(row.clone());
                        }
                        return Err(MonarrError::Policy(
                            "only failed requests can be retried".into(),
                        ));
                    }
                }
                return Err(MonarrError::NotFound(format!(
                    "request '{target_id}' not found"
                )));
            }
            if req.get("__action").and_then(Value::as_str) == Some("seerr_compat_request") {
                let reply = self.create_reply.lock().unwrap().clone();
                if let Some(reply) = reply {
                    return Ok(reply);
                }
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
                "company_search" => {
                    let query = d["query"].as_str().unwrap().to_lowercase();
                    let results = match query.as_str() {
                        "disney" => json!([
                            {"id":2, "name":"Walt Disney Pictures"},
                            {"id":6125, "name":"Walt Disney Animation Studios"}
                        ]),
                        "pixar" => json!([{"id":3, "name":"Pixar"}]),
                        "dreamworks" if d["page"] == 1 => {
                            return Ok(json!({
                                "page":1, "total_pages":2,
                                "results":[{"id":91001, "name":"DreamWorks Animation"}]
                            }))
                        }
                        "dreamworks" => json!([{"id":91002, "name":"DreamWorks Pictures"}]),
                        "universal" => json!([
                            {"id":92001, "name":"Universal Pictures"},
                            {"id":92001, "name":"Universal Pictures"},
                            {"id":0, "name":"Universal Studios"},
                            {"id":-1, "name":"Universal Films"},
                            {"id":92002, "name":"Universalist Collective"}
                        ]),
                        "warner bros" | "warner bros." => {
                            json!([{"id":93001, "name":"Warner Bros. Pictures"}])
                        }
                        "glass orchard films" => {
                            json!([{"id":94001, "name":"Glass Orchard Films"}])
                        }
                        "disney on ice" => json!([{"id":2, "name":"Walt Disney Pictures"}]),
                        "offline" => return Err(MonarrError::Network("offline".into())),
                        _ => json!([]),
                    };
                    Ok(json!({"page":1, "total_pages":1, "results":results}))
                }
                "studio_search" if d["year"] == 1900 => Err(MonarrError::Network("offline".into())),
                "studio_search" => Ok(json!({
                    "page": d["page"], "total_pages": 2, "total_results": 3,
                    "results": if d["page"] == 2 {
                        json!([{"id": 277834, "title": "Moana"}])
                    } else {
                        json!([
                            {"id":109445, "title":"Frozen", "release_date":"2013-11-27"},
                            {"id":109445, "title":"Frozen"},
                            {"id":550, "title":"Disney Story"},
                        ])
                    }
                })),
                "keyword_search" => Ok(json!({
                    "page":d["page"], "total_pages":7, "total_results":129,
                    "results":[{"id":550, "name":"Ocean", "private_token":"omit"}]
                })),
                "keyword" | "company" | "network" => Ok(json!({
                    "id":d["tmdb_id"], "name":"Ocean", "origin_country":"NZ",
                    "logo_path":"/logo.png", "private_token":"omit"
                })),
                "watch_regions" => Ok(json!({"results":[
                    {"iso_3166_1":"NZ","english_name":"New Zealand","native_name":"New Zealand","private_token":"omit"}
                ]})),
                "watch_providers" => Ok(json!({"results":[{
                    "provider_id":17,"provider_name":"Ocean TV","logo_path":"/o.png",
                    "display_priority":19, "display_priorities":{"NZ":3}, "private_token":"omit"
                }]})),
                "certifications" => Ok(json!({"certifications":{"NZ":[{
                    "certification":"PG", "meaning":"Guidance", "order":1, "private_token":"omit"
                }]}})),
                "genres" => Ok(json!({
                    "genres": [{ "id": 28, "name": "Action" }]
                })),
                "season" => {
                    let snum = d.get("season_number").and_then(Value::as_u64).unwrap_or(1);
                    Ok(json!({
                        "id": 900 + snum,
                        "season_number": snum,
                        "name": format!("Season {snum}"),
                        "episodes": [
                            { "id": 1001, "episode_number": 1, "name": "Good News About Hell", "show_id":d["tmdb_id"], "season_number":snum }
                        ]
                    }))
                }
                "collection" => {
                    let cid = d.get("tmdb_id").and_then(Value::as_u64).unwrap_or(10);
                    match cid {
                        701 => return Err(MonarrError::NotFound("Collection missing".into())),
                        702 => return Ok(json!({"id":702,"parts":[]})),
                        703 => return Ok(json!({"id":700,"parts":[{"id":5}]})),
                        704 => return Ok(json!({"id":704,"parts":[{"id":5},{"id":0}]})),
                        _ => {}
                    }
                    Ok(json!({
                        "id": cid,
                        "name": "Star Wars Collection",
                        "overview": "Sci-fi saga",
                        "poster_path": "/sw.jpg",
                        "backdrop_path": "/sw-bg.jpg",
                        "parts": [
                            { "id": 11, "title": "Star Wars", "media_type": "movie" },
                            { "id": 1891, "title": "The Empire Strikes Back", "media_type": "movie" }
                        ]
                    }))
                }
                "person" => {
                    let pid = d.get("tmdb_id").and_then(Value::as_u64).unwrap_or(1);
                    Ok(json!({
                        "id": pid,
                        "name": "David Fincher",
                        "biography": "Director",
                        "known_for_department": "Directing",
                        "profile_path": "/fincher.jpg"
                    }))
                }
                "person_credits" => {
                    let pid = d.get("tmdb_id").and_then(Value::as_u64).unwrap_or(1);
                    Ok(json!({
                        "id": pid,
                        "cast": [],
                        "crew": [{ "id": 550, "title": "Fight Club", "job": "Director", "media_type": "movie" }]
                    }))
                }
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
                        },
                        {
                            "id": 551,
                            "title": "New Arrival",
                            "media_type": d.get("kind").and_then(Value::as_str).unwrap_or("movie"),
                            "release_date": "2026-11-15",
                            "poster_path": "/new.jpg"
                        }
                    ]
                })),
            }
        }

        async fn seerr_compat_request_ids(&self) -> Result<std::collections::HashMap<String, u64>> {
            self.require_module_enabled(ModuleId::Requests).await?;
            self.numeric_ids_reply
                .lock()
                .unwrap()
                .clone()
                .map_err(MonarrError::Internal)
        }

        async fn seerr_compat_user_request_snapshot(&self, user_id: &str) -> Result<Value> {
            self.require_module_enabled(ModuleId::Requests).await?;
            if let Some(rows) = self.user_rows_override.lock().unwrap().clone() {
                return Ok(Value::Array(rows));
            }
            let rows = self
                .per_user_rows
                .lock()
                .unwrap()
                .get(user_id)
                .cloned()
                .unwrap_or_default();
            Ok(Value::Array(rows))
        }

        async fn list_library(
            &self,
            _kind: Option<MediaKind>,
        ) -> Result<Vec<monarr_core::CatalogItem>> {
            Ok(self.library_items.lock().unwrap().clone())
        }

        async fn movie_exclusion_add(&self, body: Value) -> Result<Value> {
            self.exclusions_added.lock().unwrap().push(body.clone());
            Ok(json!({ "added": true }))
        }

        async fn approve_request(&self, request_id: &str) -> Result<Value> {
            self.require_module_enabled(ModuleId::Requests).await?;
            self.approved_calls
                .lock()
                .unwrap()
                .push(request_id.to_string());
            if let Some(msg) = self.decision_policy_error.lock().unwrap().take() {
                return Err(MonarrError::Policy(msg));
            }
            if let Some(reply) = self.decision_reply_override.lock().unwrap().take() {
                return Ok(reply);
            }
            self.apply_decision(request_id, "approved")
        }

        async fn decline_request(&self, request_id: &str) -> Result<Value> {
            self.require_module_enabled(ModuleId::Requests).await?;
            self.declined_calls
                .lock()
                .unwrap()
                .push(request_id.to_string());
            if let Some(msg) = self.decision_policy_error.lock().unwrap().take() {
                return Err(MonarrError::Policy(msg));
            }
            if let Some(reply) = self.decision_reply_override.lock().unwrap().take() {
                return Ok(reply);
            }
            self.apply_decision(request_id, "declined")
        }

        async fn seerr_validate_session(&self, token: &str) -> Result<Value> {
            if let Some(val) = self.session_overrides.lock().unwrap().get(token).cloned() {
                return Ok(val);
            }
            match token {
                "sess-admin" => Ok(json!({
                    "valid": true,
                    "user": { "id": "uid-admin", "username": "admin", "role": "admin" }
                })),
                "sess-req" => Ok(json!({
                    "valid": true,
                    "user": { "id": "uid-req", "username": "req", "role": "requester" }
                })),
                _ => Ok(json!({ "valid": false })),
            }
        }

        async fn seerr_compat_user_id(&self, user_id: &str) -> Result<u64> {
            self.require_module_enabled(ModuleId::Requests).await?;
            match self.compat_user_ids.lock().unwrap().get(user_id).cloned() {
                Some(Ok(id)) => Ok(id),
                Some(Err(msg)) => Err(MonarrError::Policy(msg)),
                None => Err(MonarrError::NotFound(format!(
                    "compat user id for '{user_id}' not found"
                ))),
            }
        }

        async fn delete_request(&self, request_id: &str) -> Result<Value> {
            self.require_module_enabled(ModuleId::Requests).await?;
            self.deleted_calls
                .lock()
                .unwrap()
                .push(request_id.to_string());
            Ok(json!({ "deleted": true, "id": request_id }))
        }

        async fn seerr_authenticate_local(&self, username: &str, password: &str) -> Result<Value> {
            if (username == "alice@example.test" || username == "alice")
                && password == "ValidPass123!"
            {
                Ok(json!({
                    "token": "issued-sess-tok-123",
                    "user": {
                        "id": "uid-alice",
                        "username": "alice",
                        "email": "alice@example.test",
                        "password_hash": "$argon2id$secret-must-not-leak",
                        "permissions": 3,
                        "created_at": "2026-12-10T00:00:00Z",
                        "updated_at": "2026-12-10T00:00:00Z"
                    }
                }))
            } else {
                Err(MonarrError::Policy("invalid username or password".into()))
            }
        }

        async fn seerr_logout_session(&self, token: &str) -> Result<Value> {
            self.logout_calls.lock().unwrap().push(token.to_string());
            Ok(json!({ "revoked": true }))
        }

        async fn seerr_list_users(&self) -> Result<Value> {
            if let Some(rows) = self.users_override.lock().unwrap().clone() {
                return Ok(Value::Array(rows));
            }
            Ok(json!([
                {
                    "id": "uid-alice",
                    "username": "alice",
                    "display_name": "Alice",
                    "email": "alice@example.test",
                    "password_hash": "$argon2id$supersecret",
                    "plex_token": "plex-secret-token",
                    "permissions": 3,
                    "movie_quota_limit": 5,
                    "movie_quota_days": 7,
                    "tv_quota_limit": 3,
                    "tv_quota_days": 7,
                    "created_at": "2026-12-10T00:00:00Z",
                    "updated_at": "2026-12-10T00:00:00Z"
                }
            ]))
        }

        async fn seerr_create_user(&self, req: Value) -> Result<Value> {
            Ok(json!({
                "id": "uid-new",
                "username": req.get("username").and_then(Value::as_str).unwrap_or("newuser"),
                "email": req.get("email").and_then(Value::as_str).unwrap_or(""),
                "password_hash": "$argon2id$must-strip",
                "permissions": 1,
                "created_at": "2026-12-10T00:00:00Z",
                "updated_at": "2026-12-10T00:00:00Z"
            }))
        }

        async fn seerr_update_user(&self, id: &str, patch: Value) -> Result<Value> {
            self.updated_users
                .lock()
                .unwrap()
                .push((id.to_string(), patch.clone()));
            let perms = patch
                .get("permissions")
                .and_then(Value::as_u64)
                .unwrap_or(3);
            Ok(json!({
                "id": id,
                "username": "alice",
                "display_name": patch.get("display_name").and_then(Value::as_str).unwrap_or("Alice Updated"),
                "email": patch.get("email").and_then(Value::as_str).unwrap_or("alice@example.test"),
                "permissions": perms,
                "created_at": "2026-12-10T00:00:00Z",
                "updated_at": "2026-12-11T00:00:00Z"
            }))
        }

        async fn seerr_delete_user(&self, id: &str) -> Result<Value> {
            Ok(json!({ "deleted": true, "id": id }))
        }

        async fn seerr_user_quota(&self, _user_id: &str) -> Result<Value> {
            Ok(json!({
                "movie_used": 2,
                "movie_limit": 5,
                "movie_days": 7,
                "movie_remaining": 3,
                "tv_used": 3,
                "tv_limit": 3,
                "tv_days": 7,
                "tv_remaining": 0
            }))
        }

        async fn seerr_list_issues(&self, _filter: Value) -> Result<Value> {
            let deleted = self.deleted_issues.lock().unwrap();
            let base = vec![
                json!({
                    "id": "iss-1",
                    "kind": "movie",
                    "title": "Fight Club",
                    "tmdb_id": 550,
                    "season_number": 0,
                    "episode_number": 0,
                    "issue_type": "video",
                    "status": "open",
                    "reported_by_user_id": "uid-alice",
                    "message": "audio desync",
                    "created_at": "2026-12-10T00:00:00Z",
                    "updated_at": "2026-12-10T00:00:00Z"
                }),
                json!({
                    "id": "iss-2",
                    "kind": "tv",
                    "title": "Severance",
                    "tmdb_id": 95396,
                    "season_number": 1,
                    "episode_number": 2,
                    "issue_type": "subtitles",
                    "status": "resolved",
                    "message": "missing eng subs",
                    "created_at": "2026-12-10T01:00:00Z",
                    "updated_at": "2026-12-10T02:00:00Z"
                }),
            ];
            Ok(Value::Array(
                base.into_iter()
                    .filter(|i| {
                        i.get("id")
                            .and_then(Value::as_str)
                            .is_none_or(|id| !deleted.contains(id))
                    })
                    .collect(),
            ))
        }

        async fn seerr_report_issue(&self, req: Value) -> Result<Value> {
            Ok(json!({
                "id": "iss-new",
                "kind": req["kind"],
                "title": req["title"],
                "tmdb_id": req["tmdb_id"],
                "issue_type": req["issue_type"],
                "status": "open",
                "message": req["message"],
                "created_at": "2026-12-11T00:00:00Z",
                "updated_at": "2026-12-11T00:00:00Z"
            }))
        }

        async fn seerr_add_issue_comment(&self, issue_id: &str, req: Value) -> Result<Value> {
            let mut seq = self.comment_seq.lock().unwrap();
            *seq += 1;
            let cid = format!("cmt-{}", *seq);
            let rec = json!({
                "id": cid,
                "issue_id": issue_id,
                "user_id": req.get("user_id").cloned().unwrap_or(Value::Null),
                "body": req["body"],
                "author_name": req["author_name"],
                "created_at": "2026-12-11T00:00:00Z"
            });
            self.comments_db
                .lock()
                .unwrap()
                .insert(cid.clone(), rec.clone());
            Ok(rec)
        }

        async fn seerr_resolve_issue(&self, issue_id: &str, _resolved_by: &str) -> Result<Value> {
            Ok(json!({
                "id": issue_id,
                "kind": "movie",
                "tmdb_id": 550,
                "issue_type": "video",
                "status": "resolved",
                "message": "audio desync",
                "created_at": "2026-12-10T00:00:00Z",
                "updated_at": "2026-12-11T00:00:00Z"
            }))
        }

        async fn seerr_reopen_issue(&self, issue_id: &str) -> Result<Value> {
            Ok(json!({
                "id": issue_id,
                "kind": "movie",
                "tmdb_id": 550,
                "issue_type": "video",
                "status": "open",
                "message": "audio desync",
                "created_at": "2026-12-10T00:00:00Z",
                "updated_at": "2026-12-11T00:00:00Z"
            }))
        }

        async fn seerr_delete_issue(&self, issue_id: &str) -> Result<bool> {
            let mut del = self.deleted_issues.lock().unwrap();
            if issue_id != "iss-1" && issue_id != "iss-2" {
                return Ok(false);
            }
            Ok(del.insert(issue_id.to_string()))
        }

        async fn seerr_get_issue_comment(
            &self,
            comment_id: &str,
            actor_user_id: Option<&str>,
            is_privileged: bool,
        ) -> Result<Option<Value>> {
            let guard = self.comments_db.lock().unwrap();
            let Some(c) = guard.get(comment_id).cloned() else {
                return Ok(None);
            };
            if !is_privileged {
                let owner = c.get("user_id").and_then(Value::as_str);
                if actor_user_id.is_none() || actor_user_id != owner {
                    return Err(MonarrError::Policy(
                        "forbidden: comment belongs to another user".into(),
                    ));
                }
            }
            Ok(Some(c))
        }

        async fn seerr_update_issue_comment(
            &self,
            comment_id: &str,
            body: &str,
            actor_user_id: Option<&str>,
            is_privileged: bool,
        ) -> Result<Value> {
            let mut guard = self.comments_db.lock().unwrap();
            let Some(c) = guard.get_mut(comment_id) else {
                return Err(MonarrError::NotFound(format!(
                    "comment '{comment_id}' not found"
                )));
            };
            if !is_privileged {
                let owner = c.get("user_id").and_then(Value::as_str);
                if actor_user_id.is_none() || actor_user_id != owner {
                    return Err(MonarrError::Policy(
                        "forbidden: only the comment author or an admin may edit this comment"
                            .into(),
                    ));
                }
            }
            c["body"] = json!(body);
            Ok(c.clone())
        }

        async fn seerr_delete_issue_comment(
            &self,
            comment_id: &str,
            actor_user_id: Option<&str>,
            is_privileged: bool,
        ) -> Result<bool> {
            let mut guard = self.comments_db.lock().unwrap();
            let Some(c) = guard.get(comment_id) else {
                return Ok(false);
            };
            if !is_privileged {
                let owner = c.get("user_id").and_then(Value::as_str);
                if actor_user_id.is_none() || actor_user_id != owner {
                    return Err(MonarrError::Policy(
                        "forbidden: only the comment author or an admin may delete this comment"
                            .into(),
                    ));
                }
            }
            Ok(guard.remove(comment_id).is_some())
        }

        async fn seerr_edit_request(&self, request_id: &str, patch: Value) -> Result<Value> {
            self.require_module_enabled(ModuleId::Requests).await?;
            let mut guard = self.list_reply.lock().unwrap();
            let Some(Value::Array(ref mut rows)) = *guard else {
                return Err(MonarrError::NotFound(format!(
                    "request '{request_id}' not found"
                )));
            };
            let Some(row) = rows
                .iter_mut()
                .find(|r| r.get("id").and_then(Value::as_str) == Some(request_id))
            else {
                return Err(MonarrError::NotFound(format!(
                    "request '{request_id}' not found"
                )));
            };
            let obj = row.as_object_mut().unwrap();
            if let Some(seasons) = patch.get("seasons") {
                obj.insert("season_numbers".into(), seasons.clone());
            }
            if let Some(pid) = patch.get("profileId") {
                obj.insert("profile_id".into(), pid.clone());
            }
            if let Some(rf) = patch.get("rootFolder") {
                obj.insert("root_path".into(), rf.clone());
            }
            if let Some(sid) = patch.get("serverId") {
                obj.insert("server_id".into(), sid.clone());
            }
            if let Some(tags) = patch.get("tags") {
                obj.insert("tags".into(), tags.clone());
            }
            if let Some(is_4k) = patch.get("is4k") {
                obj.insert("is_4k".into(), is_4k.clone());
            }
            let updated = row.clone();
            if let Some(uid) = updated.get("user_id").and_then(Value::as_str) {
                if let Some(urows) = self.per_user_rows.lock().unwrap().get_mut(uid) {
                    if let Some(urow) = urows
                        .iter_mut()
                        .find(|r| r.get("id").and_then(Value::as_str) == Some(request_id))
                    {
                        *urow = updated.clone();
                    }
                }
            }
            Ok(updated)
        }

        async fn seerr_retry_request(&self, request_id: &str, _opts: Value) -> Result<Value> {
            self.require_module_enabled(ModuleId::Requests).await?;
            let mut guard = self.list_reply.lock().unwrap();
            if let Some(Value::Array(ref mut rows)) = *guard {
                if let Some(row) = rows
                    .iter_mut()
                    .find(|r| r.get("id").and_then(Value::as_str) == Some(request_id))
                {
                    if row.get("status").and_then(Value::as_str) != Some("failed") {
                        return Err(MonarrError::Policy(
                            "only failed requests can be retried".into(),
                        ));
                    }
                    let obj = row.as_object_mut().unwrap();
                    obj.insert("status".into(), json!("approved"));
                    obj.insert("media_status".into(), json!("processing"));
                    obj.insert("updated_at".into(), json!("2026-12-12T00:00:00Z"));
                    return Ok(row.clone());
                }
            }
            Err(MonarrError::NotFound(format!(
                "request '{request_id}' not found"
            )))
        }

        async fn seerr_authenticate_plex(&self, req: Value) -> Result<Value> {
            if req.get("__action").and_then(Value::as_str) == Some("authenticate_jellyfin") {
                let uname = req.get("username").and_then(Value::as_str).unwrap_or("");
                let pw = req.get("password").and_then(Value::as_str).unwrap_or("");
                let req_sid = req.get("serverId").and_then(Value::as_str);
                let mut accounts = self.jellyfin_accounts_db.lock().unwrap();
                let Some(idx) = accounts.iter().position(|(sid, _, u, p, _, _)| {
                    u == uname && p == pw && req_sid.is_none_or(|s| s == sid)
                }) else {
                    return Err(MonarrError::Policy("invalid jellyfin credentials".into()));
                };
                let (sid, remote_uid, r_uname, _, auto_create, existing_uid) =
                    accounts[idx].clone();
                let uid = if let Some(u) = existing_uid {
                    u
                } else {
                    let linked_uid = self
                        .linked_accounts_db
                        .lock()
                        .unwrap()
                        .iter()
                        .find(|(_, prov, s, r, _)| {
                            prov == "jellyfin" && s == &sid && r == &remote_uid
                        })
                        .map(|(u, ..)| u.clone());
                    if let Some(u) = linked_uid {
                        accounts[idx].5 = Some(u.clone());
                        u
                    } else if auto_create {
                        let new_uid = format!("uid-jf-{sid}-{remote_uid}");
                        accounts[idx].5 = Some(new_uid.clone());
                        self.linked_accounts_db.lock().unwrap().push((
                            new_uid.clone(),
                            "jellyfin".to_string(),
                            sid.clone(),
                            remote_uid.clone(),
                            r_uname.clone(),
                        ));
                        new_uid
                    } else {
                        return Err(MonarrError::Policy(
                            "jellyfin user auto-creation is disabled".into(),
                        ));
                    }
                };
                return Ok(json!({
                    "token": format!("sess-jf-{uid}"),
                    "user": {
                        "id": uid,
                        "username": r_uname,
                        "role": "requester",
                        "permissions": 16,
                    },
                }));
            }

            let tok = req
                .get("authToken")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let v = self.seerr_validate_session(tok).await?;
            if v.get("valid").and_then(Value::as_bool) == Some(true) {
                Ok(json!({
                    "token": tok,
                    "user": v["user"],
                }))
            } else {
                Err(MonarrError::Policy(
                    "invalid plex authentication token".into(),
                ))
            }
        }

        async fn seerr_request_password_reset(&self, email: &str) -> Result<Value> {
            if let Some(err) = self.reset_error_override.lock().unwrap().take() {
                return Err(err);
            }
            let users = self.seerr_list_users().await?;
            let list = users.as_array().cloned().unwrap_or_default();
            if let Some(u) = list.into_iter().find(|u| {
                u.get("email")
                    .and_then(Value::as_str)
                    .is_some_and(|e| e.eq_ignore_ascii_case(email))
            }) {
                if let Some(uid) = u.get("id").and_then(Value::as_str) {
                    let exp = chrono::Utc::now().timestamp() + 900;
                    self.reset_tokens_db
                        .lock()
                        .unwrap()
                        .insert(format!("auto-token-{uid}"), (uid.to_string(), exp, false));
                }
            }
            Ok(json!({ "status": "ok" }))
        }

        async fn seerr_confirm_password_reset(
            &self,
            guid: &str,
            new_password: &str,
        ) -> Result<Value> {
            let uid = {
                let mut map = self.reset_tokens_db.lock().unwrap();
                let Some((uid, exp, consumed)) = map.get_mut(guid) else {
                    return Err(MonarrError::Policy(
                        "invalid or expired password reset token".into(),
                    ));
                };
                if *consumed || *exp <= chrono::Utc::now().timestamp() {
                    return Err(MonarrError::Policy(
                        "invalid or expired password reset token".into(),
                    ));
                }
                *consumed = true;
                uid.clone()
            };
            let _ = self
                .seerr_update_user(&uid, json!({ "password": new_password }))
                .await?;
            Ok(json!({ "status": "ok" }))
        }

        async fn seerr_user_settings_get(&self, user_id: &str, section: &str) -> Result<Value> {
            let raw = self.seerr_list_users().await?;
            let Some(u) = raw
                .as_array()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .find(|u| u.get("id").and_then(Value::as_str) == Some(user_id))
            else {
                return Err(MonarrError::NotFound(format!("user '{user_id}' not found")));
            };
            match section {
                "main" => {
                    let mut out = json!({
                        "username": u["username"],
                        "email": u["email"],
                        "displayName": u["display_name"],
                        "locale": "en",
                        "region": "",
                    });
                    if let Some(saved) = self.user_main_settings_db.lock().unwrap().get(user_id) {
                        if let Some(obj) = out.as_object_mut() {
                            for (k, v) in saved {
                                obj.insert(k.clone(), v.clone());
                            }
                        }
                    }
                    Ok(out)
                }
                "permissions" => Ok(json!({
                    "permissions": u.get("permissions").and_then(Value::as_u64).unwrap_or(0)
                })),
                "password" => Ok(json!({ "hasPassword": true })),
                "notifications" => {
                    let map = self
                        .user_notify_db
                        .lock()
                        .unwrap()
                        .get(user_id)
                        .cloned()
                        .unwrap_or_default();
                    Ok(Value::Object(map))
                }
                _ => Err(MonarrError::Parse("unknown settings section".into())),
            }
        }

        async fn seerr_user_settings_update(
            &self,
            user_id: &str,
            section: &str,
            mut patch: Value,
            is_privileged: bool,
        ) -> Result<Value> {
            // Same guards as `cp_seerr_user_settings_update`.
            let actor_is_admin = patch
                .as_object_mut()
                .and_then(|o| o.remove("__actor_is_admin"))
                == Some(json!(true));
            if is_privileged && !actor_is_admin && section.starts_with("linked_accounts_") {
                return Err(MonarrError::Policy(
                    "forbidden: only the user or an admin may change linked accounts".into(),
                ));
            }
            self.settings_updates.lock().unwrap().push((
                user_id.to_string(),
                section.to_string(),
                is_privileged,
                actor_is_admin,
            ));
            match section {
                "main" => {
                    let mut map = self
                        .user_main_settings_db
                        .lock()
                        .unwrap()
                        .entry(user_id.to_string())
                        .or_default()
                        .clone();
                    if let Some(obj) = patch.as_object() {
                        for (k, v) in obj {
                            map.insert(k.clone(), v.clone());
                        }
                    }
                    self.user_main_settings_db
                        .lock()
                        .unwrap()
                        .insert(user_id.to_string(), map.clone());
                    Ok(Value::Object(map))
                }
                "permissions" => {
                    let v = self.seerr_update_user(user_id, patch).await?;
                    Ok(json!({ "permissions": v["permissions"] }))
                }
                "password" => {
                    let current = patch.get("currentPassword").and_then(Value::as_str);
                    if !is_privileged && current != Some("ValidPass123!") {
                        return Err(MonarrError::Policy("currentPassword is incorrect".into()));
                    }
                    let pw = patch
                        .get("newPassword")
                        .or_else(|| patch.get("password"))
                        .cloned()
                        .unwrap_or(Value::Null);
                    let _ = self
                        .seerr_update_user(user_id, json!({ "password": pw }))
                        .await?;
                    Ok(json!({ "updated": true }))
                }
                "notifications" => {
                    let map = patch.as_object().cloned().unwrap_or_default();
                    self.user_notify_db
                        .lock()
                        .unwrap()
                        .insert(user_id.to_string(), map.clone());
                    Ok(Value::Object(map))
                }
                "linked_accounts_plex_link" | "linked_accounts_jellyfin_link" => {
                    let prov = if section.contains("plex") {
                        "plex"
                    } else {
                        "jellyfin"
                    };
                    let sid = patch
                        .get("serverId")
                        .and_then(Value::as_str)
                        .unwrap_or("srv-default")
                        .to_string();
                    let ruid = patch
                        .get("remoteUserId")
                        .or_else(|| patch.get("plexUserId"))
                        .or_else(|| patch.get("authToken"))
                        .or_else(|| patch.get("username"))
                        .and_then(Value::as_str)
                        .unwrap_or("remote-1")
                        .to_string();
                    let rname = patch
                        .get("username")
                        .and_then(Value::as_str)
                        .unwrap_or(&ruid)
                        .to_string();
                    let mut links = self.linked_accounts_db.lock().unwrap();
                    if let Some((owner, ..)) = links.iter().find(|(u, p, s, r, _)| {
                        u != user_id && p == prov && s == &sid && r == &ruid
                    }) {
                        return Err(MonarrError::Policy(format!(
                            "external identity is already linked to another user '{owner}'"
                        )));
                    }
                    links.retain(|(u, p, s, r, _)| {
                        !(u == user_id && p == prov && s == &sid && r == &ruid)
                    });
                    links.push((
                        user_id.to_string(),
                        prov.to_string(),
                        sid.clone(),
                        ruid.clone(),
                        rname.clone(),
                    ));
                    Ok(json!({
                        "linked": true,
                        "provider": prov,
                        "serverId": sid,
                        "remoteUserId": ruid,
                        "remoteUsername": rname,
                    }))
                }
                "linked_accounts_plex_unlink" | "linked_accounts_jellyfin_unlink" => {
                    let prov = if section.contains("plex") {
                        "plex"
                    } else {
                        "jellyfin"
                    };
                    let req_sid = patch.get("serverId").and_then(Value::as_str);
                    let req_uid = patch.get("remoteUserId").and_then(Value::as_str);
                    let mut links = self.linked_accounts_db.lock().unwrap();
                    let matches: Vec<_> = links
                        .iter()
                        .filter(|(u, p, s, r, _)| {
                            u == user_id
                                && p == prov
                                && req_sid.is_none_or(|x| x == s)
                                && req_uid.is_none_or(|x| x == r)
                        })
                        .cloned()
                        .collect();
                    if matches.is_empty() {
                        return Err(MonarrError::NotFound(format!(
                            "no linked {prov} account found for user"
                        )));
                    }
                    if matches.len() > 1 {
                        return Err(MonarrError::Policy(
                            "multiple linked accounts exist; specify 'serverId' and 'remoteUserId'"
                                .into(),
                        ));
                    }
                    let (u, p, s, r, _) = &matches[0];
                    links.retain(|x| !(&x.0 == u && &x.1 == p && &x.2 == s && &x.3 == r));
                    Ok(json!({ "unlinked": true, "provider": prov, "serverId": s }))
                }
                "import_from_plex" | "import_from_jellyfin" => {
                    let prov = if section == "import_from_plex" {
                        "plex"
                    } else {
                        "jellyfin"
                    };
                    let sid = patch
                        .get("serverId")
                        .and_then(Value::as_str)
                        .unwrap_or("srv-1");
                    let ids: Vec<String> = patch
                        .get(if prov == "plex" {
                            "plexIds"
                        } else {
                            "jellyfinUserIds"
                        })
                        .and_then(Value::as_array)
                        .map(|a| {
                            a.iter()
                                .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                                .collect()
                        })
                        .unwrap_or_default();
                    let imported: Vec<Value> = ids
                        .iter()
                        .map(|id| {
                            json!({
                                "id": format!("uid-{prov}-{sid}-{id}"),
                                "username": format!("{prov}_{id}"),
                                "role": "requester",
                                "permissions": 16,
                            })
                        })
                        .collect();
                    Ok(json!({ "imported": imported.len(), "skipped": 0, "users": imported }))
                }
                _ => Err(MonarrError::Parse("unknown settings section".into())),
            }
        }

        async fn seerr_watchlist_list(&self, user_id: &str) -> Result<Value> {
            let items = self
                .watchlists_db
                .lock()
                .unwrap()
                .get(user_id)
                .cloned()
                .unwrap_or_default();
            Ok(Value::Array(items))
        }

        async fn seerr_watchlist_add(&self, user_id: &str, item: Value) -> Result<Value> {
            let mut guard = self.watchlists_db.lock().unwrap();
            let list = guard.entry(user_id.to_string()).or_default();
            let tmdb_id = item["tmdbId"].as_u64().unwrap_or(0);
            let entry = json!({
                "tmdbId": tmdb_id,
                "mediaType": item["mediaType"],
                "title": item.get("title").cloned().unwrap_or_else(|| json!(format!("tmdb:{tmdb_id}"))),
                "createdAt": "2026-12-11T00:00:00Z",
            });
            list.push(entry.clone());
            Ok(entry)
        }

        async fn seerr_watchlist_remove(
            &self,
            user_id: &str,
            tmdb_id: u64,
            kind: Option<MediaKind>,
        ) -> Result<bool> {
            let mut guard = self.watchlists_db.lock().unwrap();
            let Some(list) = guard.get_mut(user_id) else {
                return Ok(false);
            };
            let before = list.len();
            list.retain(|i| {
                i["tmdbId"].as_u64() != Some(tmdb_id)
                    || kind.is_some_and(|k| i["mediaType"] != k.as_str())
            });
            Ok(list.len() < before)
        }

        async fn seerr_override_rules_list(&self) -> Result<Value> {
            Ok(Value::Array(
                self.override_rules_db.lock().unwrap().1.clone(),
            ))
        }

        async fn seerr_override_rule_create(&self, mut rule: Value) -> Result<Value> {
            let mut guard = self.override_rules_db.lock().unwrap();
            guard.0 += 1;
            let id = guard.0;
            rule["id"] = json!(id);
            guard.1.push(rule.clone());
            Ok(rule)
        }

        async fn seerr_override_rule_update(&self, rule_id: u64, mut rule: Value) -> Result<Value> {
            let mut guard = self.override_rules_db.lock().unwrap();
            let Some(slot) = guard
                .1
                .iter_mut()
                .find(|r| r["id"].as_u64() == Some(rule_id))
            else {
                return Err(MonarrError::NotFound("override rule not found".into()));
            };
            rule["id"] = json!(rule_id);
            *slot = rule.clone();
            Ok(rule)
        }

        async fn seerr_override_rule_delete(&self, rule_id: u64) -> Result<bool> {
            let mut guard = self.override_rules_db.lock().unwrap();
            let before = guard.1.len();
            guard.1.retain(|r| r["id"].as_u64() != Some(rule_id));
            Ok(guard.1.len() < before)
        }

        async fn seerr_blocklist_list(&self) -> Result<Value> {
            Ok(Value::Array(self.blocklist_db.lock().unwrap().1.clone()))
        }

        async fn seerr_blocklist_add(&self, mut entry: Value) -> Result<Value> {
            let mut guard = self.blocklist_db.lock().unwrap();
            guard.0 += 1;
            let id = guard.0;
            entry["id"] = json!(id);
            guard.1.push(entry.clone());
            Ok(entry)
        }

        async fn seerr_blocklist_collection_add(
            &self,
            collection_id: u64,
            movies: Vec<(u64, Option<String>)>,
            _title: Option<String>,
            _user_id: Option<String>,
        ) -> Result<Value> {
            let added: Vec<_> = movies.into_iter().map(|(tmdb_id, title)| json!({
                "tmdbId":tmdb_id, "title":title, "mediaType":"movie", "collectionId":collection_id
            })).collect();
            self.blocklist_db.lock().unwrap().1.extend(added.clone());
            Ok(json!({"collectionId": collection_id, "added": added}))
        }

        async fn seerr_blocklist_collection_remove(&self, collection_id: u64) -> Result<bool> {
            let mut rows = self.blocklist_db.lock().unwrap();
            let before = rows.1.len();
            rows.1.retain(|row| row["collectionId"] != collection_id);
            Ok(rows.1.len() != before)
        }

        async fn seerr_blocklist_remove(
            &self,
            tmdb_id: u64,
            _kind: Option<MediaKind>,
        ) -> Result<bool> {
            let mut guard = self.blocklist_db.lock().unwrap();
            let before = guard.1.len();
            guard.1.retain(|e| e["tmdbId"].as_u64() != Some(tmdb_id));
            Ok(guard.1.len() < before)
        }

        async fn seerr_media_list(&self) -> Result<Value> {
            let items = self.library_items.lock().unwrap().clone();
            let overrides = self.media_overrides_db.lock().unwrap().clone();
            let deleted = self.deleted_media_db.lock().unwrap().clone();
            let out: Vec<Value> = items
                .into_iter()
                .filter(|i| !deleted.contains(&i.id))
                .map(|i| {
                    let status = overrides.get(&i.id).copied().unwrap_or(3);
                    let tmdb_id = i
                        .external_id
                        .as_deref()
                        .and_then(|s| s.strip_prefix("tmdb:"))
                        .and_then(|d| d.parse::<u64>().ok());
                    json!({
                        "id": i.id,
                        "mediaType": i.kind.as_str(),
                        "tmdbId": tmdb_id,
                        "title": i.title,
                        "status": status,
                    })
                })
                .collect();
            Ok(Value::Array(out))
        }

        async fn seerr_media_set_status(&self, media_id: &str, status: &str) -> Result<Value> {
            let code = match status {
                "available" => 5,
                "partial" => 4,
                "processing" => 3,
                "pending" => 2,
                _ => 1,
            };
            self.media_overrides_db
                .lock()
                .unwrap()
                .insert(media_id.to_string(), code);
            Ok(json!({ "id": media_id, "status": code }))
        }

        async fn seerr_media_delete(&self, media_id: &str) -> Result<bool> {
            Ok(self
                .deleted_media_db
                .lock()
                .unwrap()
                .insert(media_id.to_string()))
        }

        async fn detach_catalog_item_files(
            &self,
            media_id: &str,
            is_4k: Option<bool>,
        ) -> Result<Value> {
            if let Some(err) = self.detach_error_override.lock().unwrap().take() {
                return Err(err);
            }
            let target = media_id.trim();
            if target.is_empty() {
                return Err(MonarrError::Parse("media_id is required".into()));
            }
            let items = self.library_items.lock().unwrap().clone();
            let resolved = if let Some(exact) = items.iter().find(|i| i.id == target) {
                if exact.kind.is_restricted() {
                    return Err(MonarrError::Policy("catalog scope unavailable".into()));
                }
                exact.clone()
            } else if target.bytes().all(|b| b.is_ascii_digit()) {
                let tid = target
                    .parse::<u64>()
                    .ok()
                    .filter(|&n| n > 0)
                    .ok_or_else(|| {
                        MonarrError::NotFound(format!("media item '{target}' not found"))
                    })?;
                let mut matches: Vec<monarr_core::CatalogItem> = items
                    .into_iter()
                    .filter(|i| {
                        matches!(i.kind, MediaKind::Movie | MediaKind::Tv)
                            && (i
                                .external_id
                                .as_deref()
                                .and_then(|s| s.strip_prefix("tmdb:"))
                                .and_then(|d| d.parse::<u64>().ok())
                                == Some(tid)
                                || i.metadata_json.get("tmdb_id").and_then(Value::as_u64)
                                    == Some(tid))
                    })
                    .collect();
                match matches.len() {
                    0 => {
                        return Err(MonarrError::NotFound(format!(
                            "media item '{target}' not found"
                        )));
                    }
                    1 => matches.remove(0),
                    _ => {
                        return Err(MonarrError::Policy(
                            "ambiguous media target; specify unique catalog item id".into(),
                        ));
                    }
                }
            } else {
                return Err(MonarrError::NotFound(format!(
                    "media item '{target}' not found"
                )));
            };

            if *self.runtime_mutations_locked.lock().unwrap() {
                return Err(MonarrError::Policy(
                    "runtime mutations are locked in config; 'detach_catalog_item_files' refused"
                        .into(),
                ));
            }

            let mut files = self.library_files.lock().unwrap();
            let mut detached_ids = Vec::new();
            let is_4k_label = |label: &str| {
                let lower = label.to_ascii_lowercase();
                lower.contains("2160p") || lower.contains("4k") || lower.contains("uhd")
            };
            files.retain(|f| {
                if f.get("catalog_item_id").and_then(Value::as_str) != Some(resolved.id.as_str()) {
                    return true;
                }
                let ql = f.get("quality_label").and_then(Value::as_str).unwrap_or("");
                if is_4k.is_some_and(|want| is_4k_label(ql) != want) {
                    return true;
                }
                if let Some(fid) = f.get("id").and_then(Value::as_str) {
                    detached_ids.push(fid.to_string());
                }
                false
            });
            let remaining = files
                .iter()
                .filter(|f| {
                    f.get("catalog_item_id").and_then(Value::as_str) == Some(resolved.id.as_str())
                })
                .count();
            drop(files);

            self.detached_media_calls
                .lock()
                .unwrap()
                .push((resolved.id.clone(), is_4k));
            Ok(json!({
                "catalog_item_id": resolved.id,
                "kind": resolved.kind.as_str(),
                "detached_file_ids": detached_ids,
                "detached_count": detached_ids.len(),
                "remaining_files": remaining,
                "disk_preserved": true,
                "seeds_preserved": true,
            }))
        }

        async fn quality_profiles_list(&self, _kind: Option<MediaKind>) -> Result<Value> {
            Ok(json!([
                { "id": 1, "name": "HD-1080p" },
                { "id": 2, "name": "Ultra-HD" }
            ]))
        }

        async fn radarr_compat_root_folders(&self) -> Result<Value> {
            Ok(json!([{ "id": 1, "path": "/media/movies", "freeSpace": 1024 }]))
        }

        async fn sonarr_compat_root_folders(&self) -> Result<Value> {
            Ok(json!([{ "id": 1, "path": "/media/tv", "freeSpace": 2048 }]))
        }

        async fn activity_history(&self, item_id: Option<&str>, _limit: usize) -> Result<Value> {
            let events = self.activity_events.lock().unwrap().clone();
            let filtered: Vec<Value> = events
                .into_iter()
                .filter(|ev| {
                    item_id.is_none_or(|id| {
                        ev.get("catalog_item_id").and_then(Value::as_str) == Some(id)
                    })
                })
                .collect();
            Ok(Value::Array(filtered))
        }

        async fn plex_sessions(&self) -> Result<Value> {
            Ok(json!([]))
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
    async fn seerr_discovery_metadata_is_private_typed_and_read_only() {
        use axum::http::Method;
        let ctrl = Arc::new(SeerrCompatTestControl::new());
        let app = compat_app_with_lan_bypass(ctrl.clone(), true);
        for (route, pointer, expected) in [
            ("search/company?query=pixar", "/results/0/id", json!(3)),
            (
                "search/keyword?query=ocean&page=3",
                "/totalResults",
                json!(129),
            ),
            ("keyword/4", "/id", json!(4)),
            ("studio/7", "/logoPath", json!("/logo.png")),
            ("network/213", "/originCountry", json!("NZ")),
            ("watchproviders/regions", "/0/iso_3166_1", json!("NZ")),
            (
                "watchproviders/movies?watchRegion=nz",
                "/0/displayPriority",
                json!(3),
            ),
            (
                "watchproviders/tv?watchRegion=NZ",
                "/0/name",
                json!("Ocean TV"),
            ),
            (
                "certifications/movie",
                "/certifications/NZ/0/certification",
                json!("PG"),
            ),
            ("certifications/tv", "/certifications/NZ/0/order", json!(1)),
            (
                "discover/movies/language/ja?language=en-US",
                "/language/englishName",
                json!("Japanese"),
            ),
            (
                "discover/tv/language/ko?page=2",
                "/language/iso_639_1",
                json!("ko"),
            ),
        ] {
            let path = format!("/seerr/api/v1/{route}");
            let clean = path.split('?').next().unwrap();
            assert!(
                crate::auth::seerr_session_allowed_route(&Method::GET, clean, false, false),
                "{path}"
            );
            assert!(!crate::auth::seerr_session_allowed_route(
                &Method::POST,
                clean,
                false,
                false
            ));
            let (status, _) = call_seerr(&app, "GET", &path, None, None).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}");
            let (status, body) = call_seerr(&app, "GET", &path, Some("seerr-key-123"), None).await;
            assert_eq!(status, StatusCode::OK, "{path}: {body}");
            assert_eq!(body.pointer(pointer), Some(&expected), "{path}: {body}");
            assert!(!body.to_string().contains("private_token"));
            if !route.starts_with("discover") {
                assert!(!body.to_string().contains("mediaInfo"));
            }
        }
        assert!(!crate::auth::seerr_session_allowed_route(
            &Method::GET,
            "/seerr/api/v1/studio/7/edit",
            false,
            false
        ));
        let requests = ctrl.submitted.lock().unwrap();
        assert!(requests
            .iter()
            .any(|r| r["__discover"]["original_language"] == "ja"
                && r["__discover"]["language"] == "en-US"));
    }

    #[tokio::test]
    async fn seerr_discovery_filters_survive_the_router_without_untrusted_fields() {
        let ctrl = Arc::new(SeerrCompatTestControl::new());
        let app = compat_app_with_lan_bypass(ctrl.clone(), true);
        let key = Some("seerr-key-123");
        for path in [
            "discover/movies?mode=detail",
            "discover/tv?network=5&network=6",
            "discover/tv/language/english",
            "keyword/0",
            "search/keyword?query=%20",
            "watchproviders/movies",
            "watchproviders/tv?watchRegion=foo",
        ] {
            let (status, _) =
                call_seerr(&app, "GET", &format!("/seerr/api/v1/{path}"), key, None).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{path}");
        }
        assert!(ctrl.submitted.lock().unwrap().is_empty());
        let (status, body) = call_seerr(&app, "GET",
            "/seerr/api/v1/discover/tv?network=42&genre=18&keywords=9%7C12&language=it-IT&page=3&voteCountGte=8", key, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            ctrl.submitted.lock().unwrap().last().unwrap()["__discover"],
            json!({
                "kind":"tv","mode":"discover","network":"42","genre":"18","keywords":"9|12",
                "language":"it-IT","page":3,"voteCountGte":"8"
            })
        );
    }

    #[tokio::test]
    async fn seerr_compat_auth_discover_detail_and_requests_work() {
        let ctrl = Arc::new(SeerrCompatTestControl::new());
        let app = compat_app_with_lan_bypass(ctrl.clone(), true);

        // Public Seerr status returns 200 without auth; protected endpoints fail closed (401) even with LAN bypass.
        let (s, _) = call_seerr(&app, "GET", "/seerr/api/v1/status", None, None).await;
        assert_eq!(s, StatusCode::OK);
        let (s, _) = call_seerr(&app, "GET", "/seerr/api/v1/request", None, None).await;
        assert_eq!(s, StatusCode::UNAUTHORIZED);
        let (s, _) = call_seerr(
            &app,
            "GET",
            "/seerr/api/v1/request",
            Some("admin-tok"),
            None,
        )
        .await;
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
        assert_eq!(disc["results"].as_array().unwrap().len(), 1);
        assert_eq!(disc["results"][0]["title"], "New Arrival");
        assert_eq!(disc["results"][0]["releaseDate"], "2026-11-15");
        assert_eq!(disc["results"][0]["posterPath"], "/new.jpg");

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
        assert_eq!(srch["results"][0]["releaseDate"], "1999-10-15");
        assert_eq!(srch["results"][0]["posterPath"], "/p.jpg");
        assert_eq!(srch["results"][0]["mediaInfo"]["ratingKey"], "5500");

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
        assert_eq!(gmov["results"][0]["title"], "New Arrival");

        for invalid in [
            json!([0, -1]),
            json!([0.5]),
            json!([2147483648_i64]),
            json!("0,2147483648"),
        ] {
            let (s, _) = post_compat_request(
                &app,
                json!({ "mediaType": "tv", "mediaId": 203857, "seasons": invalid }),
            )
            .await;
            assert_eq!(s, StatusCode::BAD_REQUEST);
        }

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
        assert_eq!(native_disc["results"].as_array().unwrap().len(), 1);
        assert_eq!(native_disc["results"][0]["title"], "New Arrival");
        assert_eq!(native_disc["results"][0]["monarr_status"], "not_requested");
    }

    async fn native_search(app: &axum::Router, query: &str) -> Value {
        let req = Request::builder()
            .uri(format!("/api/v1/discover/search?{query}"))
            .header(header::AUTHORIZATION, "Bearer admin-tok")
            .body(Body::empty())
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers()[header::CACHE_CONTROL], "private, no-store");
        serde_json::from_slice(&to_bytes(resp.into_body(), usize::MAX).await.unwrap()).unwrap()
    }

    fn studio_ids(call: &Value) -> Vec<u64> {
        let mut ids: Vec<u64> = call["studio"]
            .as_str()
            .unwrap()
            .split('|')
            .map(|id| id.parse().unwrap())
            .collect();
        ids.sort_unstable();
        ids
    }

    #[tokio::test]
    async fn studio_search_pages_keep_tracked_movies_and_preserve_title_search() {
        let ctrl = Arc::new(SeerrCompatTestControl::new());
        *ctrl.tracking_reply.lock().unwrap() = Some(json!({"items":[
            {"kind":"movie","tmdb_id":109445,"visible":false,"monarr_status":"pending","request_id":"private"}
        ]}));
        let app = compat_app(ctrl.clone());
        let first = native_search(&app, "q=%20Disney%20&kind=movie").await;
        assert_eq!(first["studio"], "Disney");
        assert_eq!(first["total_pages"], 2);
        let films = first["candidates"].as_array().unwrap();
        assert_eq!(films.len(), 3, "deduplicate within and across sources");
        assert_eq!(films[0]["title"], "Frozen");
        assert_eq!(films[0]["tmdb_id"], 109445);
        assert_eq!(films[0]["studio_match"], true);
        assert_eq!(films[0]["monarr_status"], "pending");
        assert!(films[0].get("request_id").is_none());
        assert_eq!(films[2]["title"], "Disney on Ice");
        assert!(films[2].get("studio_match").is_none());
        let second = native_search(&app, "q=disney&kind=movie&page=2").await;
        assert_eq!(second["page"], 2);
        assert_eq!(second["candidates"][0]["title"], "Moana");
        assert_eq!(second["candidates"].as_array().unwrap().len(), 1);
        let fallback = native_search(&app, "q=disney&kind=movie&year=1900").await;
        assert_eq!(fallback["candidates"][0]["title"], "disney");
        let submitted = ctrl.submitted.lock().unwrap();
        let calls = submitted.iter().map(|v| &v["__discover"]);
        for name in ["Disney", "Pixar"] {
            let count = calls
                .clone()
                .filter(|d| {
                    d["mode"] == "company_search"
                        && d["query"].as_str().unwrap().eq_ignore_ascii_case(name)
                })
                .count();
            assert_eq!(
                count, 1,
                "reuse {name} company IDs across pages and filters"
            );
        }
        let studios: Vec<_> = calls.filter(|d| d["mode"] == "studio_search").collect();
        assert_eq!(studios.len(), 3);
        assert_eq!(studios[1]["page"], 2);
        assert_eq!(studios[2]["year"], 1900);
        for call in studios {
            assert_eq!(studio_ids(call), [2_u64, 3, 6125]);
        }
    }

    #[tokio::test]
    async fn studio_search_uses_provider_ids_for_known_and_unlisted_companies() {
        let ctrl = Arc::new(SeerrCompatTestControl::new());
        let app = compat_app(ctrl.clone());
        for (query, expected) in [
            ("q=DreamWorks&kind=movie", vec![91001_u64, 91002]),
            ("q=universal&kind=movie", vec![92001]),
            ("q=Warner%20Bros&kind=movie", vec![93001]),
            ("q=Glass%20Orchard%20Films&kind=movie", vec![94001]),
            ("q=Pixar&kind=movie", vec![3]),
        ] {
            let body = native_search(&app, query).await;
            assert_eq!(body["candidates"][0]["studio_match"], true, "{query}");
            let calls = std::mem::take(&mut *ctrl.submitted.lock().unwrap());
            let mut studios = calls
                .iter()
                .map(|v| &v["__discover"])
                .filter(|d| d["mode"] == "studio_search");
            assert_eq!(studio_ids(studios.next().unwrap()), expected, "{query}");
            assert!(
                studios.next().is_none(),
                "combine company IDs in one request"
            );
        }
    }

    #[tokio::test]
    async fn studio_search_keeps_title_results_without_a_confident_company_match() {
        let ctrl = Arc::new(SeerrCompatTestControl::new());
        let app = compat_app(ctrl.clone());
        let series = native_search(&app, "q=Disney&kind=tv").await;
        assert_eq!(series["candidates"][0]["kind"], "tv");
        assert!(series.get("studio").is_none());
        assert!(
            ctrl.submitted.lock().unwrap().is_empty(),
            "TV skips studio lookup"
        );
        for query in [
            "q=Disney%20on%20Ice&kind=movie",
            "q=Fight&kind=movie",
            "q=offline&kind=movie",
        ] {
            let titles = native_search(&app, query).await;
            assert!(titles.get("studio").is_none());
            assert_eq!(titles["candidates"][0]["tmdb_id"], 550);
            let calls = std::mem::take(&mut *ctrl.submitted.lock().unwrap());
            let mut modes = calls.iter().map(|v| &v["__discover"]["mode"]);
            assert!(modes.clone().any(|mode| mode == "company_search"));
            assert!(!modes.any(|mode| mode == "studio_search"));
        }
    }

    #[tokio::test]
    async fn discover_feeds_use_current_global_membership_but_direct_search_keeps_matches() {
        let ctrl = Arc::new(SeerrCompatTestControl::new());
        let app = compat_app(ctrl.clone());
        let native = |path: &'static str| {
            let req = Request::builder()
                .uri(path)
                .header(header::AUTHORIZATION, "Bearer admin-tok")
                .body(Body::empty())
                .unwrap();
            app.clone().oneshot(req)
        };

        *ctrl.tracking_reply.lock().unwrap() = Some(json!({"items":[
            {"kind":"movie","tmdb_id":550,"visible":false,"monarr_status":"tracking"},
            {"kind":"tv","tmdb_id":551,"monarr_status":"pending"}
        ]}));
        for (path, expected) in [
            ("/api/v1/discover/trending?page=2", Some(551)),
            ("/api/v1/discover/trending?genre=28", Some(551)),
            ("/api/v1/discover/movies?year=2026", Some(551)),
            ("/api/v1/discover/popular", Some(551)),
            ("/api/v1/discover/upcoming", Some(551)),
            ("/api/v1/requests/discover?kind=movie", Some(551)),
            ("/api/v1/discover/tv", None),
            ("/api/v1/discover/upcoming?kind=tv", None),
            ("/api/v1/requests/discover?kind=tv", None),
        ] {
            let resp = native(path).await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "{path}");
            assert_eq!(resp.headers()[header::CACHE_CONTROL], "private, no-store");
            let body: Value =
                serde_json::from_slice(&to_bytes(resp.into_body(), usize::MAX).await.unwrap())
                    .unwrap();
            let rows = body["results"].as_array().unwrap();
            assert_eq!(
                rows.len(),
                usize::from(expected.is_some()),
                "{path}: {body}"
            );
            if let Some(id) = expected {
                assert_eq!(rows[0]["tmdb_id"], id);
            }
        }
        for path in [
            "/seerr/api/v1/movie/360/similar",
            "/seerr/api/v1/movie/360/recommendations",
            "/seerr/api/v1/discover/movies/upcoming",
            "/seerr/api/v1/discover/movies/language/es",
            "/seerr/api/v1/discover/tv/language/ja",
            "/seerr/api/v1/discover/keyword/42",
            "/seerr/api/v1/discover/studio/7",
            "/seerr/api/v1/discover/tv/network/213",
            "/seerr/api/v1/tv/360/recommendations",
        ] {
            let (status, body) = call_seerr(&app, "GET", path, Some("seerr-key-123"), None).await;
            assert_eq!(status, StatusCode::OK, "{path}: {body}");
            let rows = body["results"].as_array().unwrap();
            assert_eq!(
                rows.len(),
                usize::from(!path.contains("/tv/")),
                "{path}: {body}"
            );
            assert!(rows.iter().all(|row| row["id"] == 551));
        }
        for path in [
            "/api/v1/discover/search?q=Fight",
            "/api/v1/requests/discover?q=Fight",
        ] {
            let resp = native(path).await.unwrap();
            let body: Value =
                serde_json::from_slice(&to_bytes(resp.into_body(), usize::MAX).await.unwrap())
                    .unwrap();
            assert_eq!(body["candidates"][0]["monarr_status"], "tracking");
            assert!(body["candidates"][0].get("request_id").is_none());
        }
        *ctrl.tracking_reply.lock().unwrap() = Some(json!({"items":[]}));
        let resp = native("/api/v1/discover/popular").await.unwrap();
        let body: Value =
            serde_json::from_slice(&to_bytes(resp.into_body(), usize::MAX).await.unwrap()).unwrap();
        assert_eq!(body["results"].as_array().unwrap().len(), 2);
        *ctrl.tracking_reply.lock().unwrap() = Some(json!({}));
        let resp = native("/api/v1/discover/popular").await.unwrap();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    fn compat_app_with_lan_bypass(
        ctrl: Arc<SeerrCompatTestControl>,
        auth_bypass_local_lan: bool,
    ) -> axum::Router {
        build_router(
            WebAppState {
                cfg: WebConfig {
                    auth_token: Some(SecretString::new("admin-tok")),
                    seerr_compat_api_key: Some(SecretString::new("seerr-key-123")),
                    auth_bypass_local_lan,
                    ..Default::default()
                },
                control: ctrl,
                mcp: None,
                events: EventBus::new(8),
            },
            None,
        )
    }

    fn compat_app(ctrl: Arc<SeerrCompatTestControl>) -> axum::Router {
        compat_app_with_lan_bypass(ctrl, false)
    }

    async fn post_compat_request(app: &axum::Router, body: Value) -> (StatusCode, Value) {
        call_seerr(
            app,
            "POST",
            "/seerr/api/v1/request",
            Some("seerr-key-123"),
            Some(body),
        )
        .await
    }

    #[tokio::test]
    async fn seerr_compat_create_maps_persisted_pending_and_approved_records() {
        let ctrl = Arc::new(SeerrCompatTestControl::new());
        let app = compat_app(ctrl.clone());

        // Runtime-shaped record whose TMDB identity is persisted only in `external_id`.
        *ctrl.create_reply.lock().unwrap() = Some(json!({
            "id": "req-pending-7",
            "kind": "tv",
            "title": "Pending Show",
            "external_id": "tmdb:203857",
            "tmdb_id": null,
            "status": "pending",
            "media_status": "pending",
            "season_numbers": [0, 3],
            "is_4k": false,
            "created_at": "2026-12-07T09:00:00Z"
        }));
        let (s, pending) = post_compat_request(
            &app,
            json!({ "mediaType": "tv", "mediaId": 203857, "seasons": [0, 3] }),
        )
        .await;
        assert_eq!(s, StatusCode::CREATED);
        assert_eq!(pending["id"], "req-pending-7");
        assert_eq!(
            pending["status"], 1,
            "pending must not be reported approved"
        );
        assert_eq!(pending["media"]["status"], 2);
        assert_eq!(pending["media"]["tmdbId"], 203857);
        assert_eq!(
            pending["seasons"],
            json!([{ "seasonNumber": 0 }, { "seasonNumber": 3 }])
        );
        assert_eq!(ctrl.submitted.lock().unwrap()[0]["seasons"], json!([0, 3]));
        assert_eq!(pending["createdAt"], "2026-12-07T09:00:00Z");

        *ctrl.create_reply.lock().unwrap() = Some(json!({
            "id": "req-approved-8",
            "kind": "movie",
            "title": "Approved Film",
            "external_id": "tmdb:550",
            "tmdb_id": 550,
            "status": "approved",
            "media_status": "processing",
            "season_numbers": null,
            "is_4k": true,
            "created_at": "2026-12-07T10:00:00Z"
        }));
        let (s, approved) = post_compat_request(
            &app,
            json!({ "mediaType": "movie", "mediaId": 550, "is4k": true }),
        )
        .await;
        assert_eq!(s, StatusCode::CREATED);
        assert_eq!(approved["id"], "req-approved-8");
        assert_eq!(approved["status"], 2);
        assert_eq!(approved["media"]["status"], 3);
        assert_eq!(approved["media"]["tmdbId"], 550);
        assert_eq!(approved["is4k"], true);
        assert_eq!(approved["seasons"], json!([]));

        let submitted = ctrl.submitted.lock().unwrap();
        assert_eq!(submitted.len(), 2);
        assert_eq!(submitted[0]["mediaId"], 203857);
        assert_eq!(submitted[1]["is4k"], true);
    }

    fn with_field_override(base: &Value, key: &str, replacement: Option<Value>) -> Value {
        let mut copy = base.clone();
        match replacement {
            Some(v) => copy[key] = v,
            None => {
                copy.as_object_mut().unwrap().remove(key);
            }
        }
        copy
    }

    /// Mutations that break persisted identity or status-map invariants on both create and list.
    fn common_invalid_record_mutations() -> Vec<(&'static str, &'static str, Option<Value>)> {
        vec![
            ("missing id", "id", None),
            ("null id", "id", Some(Value::Null)),
            ("blank id", "id", Some(json!("  "))),
            ("zero numeric id", "id", Some(json!(0))),
            ("missing kind", "kind", None),
            ("conflicting type", "type", Some(json!("tv"))),
            ("zero tmdb_id", "tmdb_id", Some(json!(0))),
            ("negative tmdb_id", "tmdb_id", Some(json!(-1))),
            ("non-numeric tmdb_id", "tmdb_id", Some(json!("550"))),
            (
                "zero tmdb external_id",
                "external_id",
                Some(json!("tmdb:0")),
            ),
            (
                "malformed tmdb external_id",
                "external_id",
                Some(json!("tmdb:abc")),
            ),
            (
                "conflicting tmdb external_id",
                "external_id",
                Some(json!("tmdb:551")),
            ),
            ("missing status", "status", None),
            ("unknown status", "status", Some(json!("queued"))),
            ("non-string status", "status", Some(json!(2))),
            (
                "pending status with processing media",
                "status",
                Some(json!("pending")),
            ),
            (
                "available status with processing media",
                "status",
                Some(json!("available")),
            ),
            ("missing media status", "media_status", None),
            (
                "unknown media status",
                "media_status",
                Some(json!("downloading")),
            ),
            (
                "approved status with declined media",
                "media_status",
                Some(json!("declined")),
            ),
            (
                "approved status with failed media",
                "media_status",
                Some(json!("failed")),
            ),
            ("missing created_at", "created_at", None),
            ("blank created_at", "created_at", Some(json!("   "))),
            (
                "conflicting media.mediaType",
                "media",
                Some(json!({ "mediaType": "tv", "tmdbId": 550 })),
            ),
            (
                "conflicting media.tmdbId",
                "media",
                Some(json!({ "mediaType": "movie", "tmdbId": 551 })),
            ),
            (
                "conflicting media.status",
                "media",
                Some(json!({ "mediaType": "movie", "tmdbId": 550, "status": 5 })),
            ),
        ]
    }

    #[tokio::test]
    async fn seerr_compat_create_refuses_unmappable_records_without_inventing_fields() {
        let ctrl = Arc::new(SeerrCompatTestControl::new());
        let app = compat_app(ctrl.clone());
        let valid = json!({
            "id": "req-real-1",
            "kind": "movie",
            "tmdb_id": 550,
            "status": "approved",
            "media_status": "processing",
            "created_at": "2026-12-07T10:00:00Z"
        });

        let mut cases: Vec<(&str, Value)> = vec![
            ("non-object reply", json!("ok")),
            ("empty object", json!({})),
            (
                "tvdb-only tv record",
                persisted_record(json!({
                    "id": "req-tvdb-1",
                    "kind": "tv",
                    "title": "Watchlist Show",
                    "external_id": "tvdb:81189",
                    "requested_by": "pinned-requester",
                    "status": "approved",
                    "catalog_item_id": null,
                    "created_at": "2026-12-07T12:00:00Z",
                    "updated_at": "2026-12-07T12:00:00Z",
                    "tvdb_id": 81189,
                    "media_status": "processing"
                })),
            ),
        ];
        let mut mutations = common_invalid_record_mutations();
        mutations.extend([
            ("unsupported kind", "kind", Some(json!("music"))),
            ("kind differs from submission", "kind", Some(json!("tv"))),
            ("missing tmdb id", "tmdb_id", None),
            (
                "tmdb id differs from submission",
                "tmdb_id",
                Some(json!(551)),
            ),
        ]);
        for (label, key, replacement) in mutations {
            cases.push((label, with_field_override(&valid, key, replacement)));
        }

        for (label, reply) in cases {
            *ctrl.create_reply.lock().unwrap() = Some(reply);
            let (s, body) =
                post_compat_request(&app, json!({ "mediaType": "movie", "mediaId": 550 })).await;
            assert_eq!(s, StatusCode::INTERNAL_SERVER_ERROR, "{label}: {body}");
            assert!(body.get("id").is_none(), "{label} invented an id: {body}");
            assert!(
                body.get("status").is_none(),
                "{label} invented a status: {body}"
            );
            assert!(
                body.get("media").is_none(),
                "{label} invented media: {body}"
            );
            assert!(
                body["message"]
                    .as_str()
                    .is_some_and(|m| m.contains("unconfirmed")),
                "{label}: {body}"
            );
        }

        // The untouched control still maps, so each refusal above comes from its one defect.
        *ctrl.create_reply.lock().unwrap() = Some(valid);
        let (s, body) =
            post_compat_request(&app, json!({ "mediaType": "movie", "mediaId": 550 })).await;
        assert_eq!(s, StatusCode::CREATED);
        assert_eq!(body["id"], "req-real-1");
        assert_eq!(body["status"], 2);
    }

    /// Round-trips through the persisted record type so fixtures carry the runtime serialization.
    fn persisted_record(fields: Value) -> Value {
        let rec: monarr_core::MediaRequestRecord =
            serde_json::from_value(fields).expect("fixture matches MediaRequestRecord");
        serde_json::to_value(rec).unwrap()
    }

    fn approved_movie_record() -> Value {
        persisted_record(json!({
            "id": "6f0c2a55-0b8e-4f3e-9d2a-000000000002",
            "kind": "movie",
            "title": "Approved Film",
            "external_id": "tmdb:550",
            "requested_by": "pinned-requester",
            "status": "approved",
            "catalog_item_id": null,
            "created_at": "2026-12-07T10:00:00Z",
            "updated_at": "2026-12-07T10:05:00Z",
            "tmdb_id": 550,
            "is_4k": true,
            "media_status": "processing"
        }))
    }

    async fn list_compat_requests(app: &axum::Router, query: &str) -> (StatusCode, Value) {
        call_seerr(
            app,
            "GET",
            &format!("/seerr/api/v1/request?{query}"),
            Some("seerr-key-123"),
            None,
        )
        .await
    }

    #[tokio::test]
    async fn seerr_compat_list_maps_runtime_records_consistently_with_create() {
        let ctrl = Arc::new(SeerrCompatTestControl::new());
        let app = compat_app(ctrl.clone());
        let pending_tv = persisted_record(json!({
            "id": "6f0c2a55-0b8e-4f3e-9d2a-000000000001",
            "kind": "tv",
            "title": "Pending Show",
            "external_id": "tmdb:203857",
            "requested_by": "pinned-requester",
            "status": "pending",
            "catalog_item_id": null,
            "created_at": "2026-12-07T09:00:00Z",
            "updated_at": "2026-12-07T09:00:00Z",
            "season_numbers": [1, 3],
            "media_status": "pending"
        }));
        let approved_movie = approved_movie_record();
        // Well formed native records Seerr cannot address are omitted rather than refused.
        let music = persisted_record(json!({
            "id": "6f0c2a55-0b8e-4f3e-9d2a-000000000003",
            "kind": "music",
            "title": "Native Album",
            "external_id": "musicbrainz:5b11f4ce-a62d-471e-81fc-a69a8278c7da",
            "requested_by": "pinned-requester",
            "status": "pending",
            "catalog_item_id": null,
            "created_at": "2026-12-07T11:00:00Z",
            "updated_at": "2026-12-07T11:00:00Z",
            "media_status": "pending"
        }));
        let tvdb_only = persisted_record(json!({
            "id": "6f0c2a55-0b8e-4f3e-9d2a-000000000004",
            "kind": "tv",
            "title": "Watchlist Show",
            "external_id": "tvdb:81189",
            "requested_by": "pinned-requester",
            "status": "approved",
            "catalog_item_id": null,
            "created_at": "2026-12-07T12:00:00Z",
            "updated_at": "2026-12-07T12:00:00Z",
            "tvdb_id": 81189,
            "media_status": "processing"
        }));
        *ctrl.list_reply.lock().unwrap() =
            Some(json!([pending_tv, approved_movie, music, tvdb_only]));

        let (s, all) = list_compat_requests(&app, "take=10&skip=0&filter=all").await;
        assert_eq!(s, StatusCode::OK, "{all}");
        assert_eq!(
            all["pageInfo"],
            json!({ "pages": 1, "pageSize": 10, "results": 2, "page": 1 })
        );
        let listed = all["results"].as_array().unwrap().clone();
        assert_eq!(listed.len(), 2, "{all}");
        // Newest first, with the persisted IDs, states and creation times.
        assert_eq!(listed[0]["id"], approved_movie["id"]);
        assert_eq!(listed[0]["type"], "movie");
        assert_eq!(listed[0]["status"], 2);
        assert_eq!(listed[0]["media"]["status"], 3);
        assert_eq!(listed[0]["media"]["tmdbId"], 550);
        assert_eq!(listed[0]["is4k"], true);
        assert_eq!(listed[0]["createdAt"], approved_movie["created_at"]);
        assert_eq!(listed[1]["id"], pending_tv["id"]);
        assert_eq!(listed[1]["type"], "tv");
        assert_eq!(
            listed[1]["status"], 1,
            "pending must not be reported approved"
        );
        assert_eq!(listed[1]["media"]["status"], 2);
        assert_eq!(listed[1]["media"]["tmdbId"], 203857);
        assert_eq!(
            listed[1]["seasons"],
            json!([{ "seasonNumber": 1 }, { "seasonNumber": 3 }])
        );
        assert_eq!(listed[1]["createdAt"], pending_tv["created_at"]);

        // Re-adding returns exactly the entry the list reports for the same persisted record.
        for (record, body, entry) in [
            (
                &pending_tv,
                json!({ "mediaType": "tv", "mediaId": 203857, "seasons": [1, 3] }),
                &listed[1],
            ),
            (
                &approved_movie,
                json!({ "mediaType": "movie", "mediaId": 550, "is4k": true }),
                &listed[0],
            ),
        ] {
            *ctrl.create_reply.lock().unwrap() = Some(record.clone());
            let (s, created) = post_compat_request(&app, body).await;
            assert_eq!(s, StatusCode::CREATED, "{created}");
            assert_eq!(&created, entry);
        }

        for (filter, expected) in [
            ("pending", vec![&pending_tv]),
            ("approved", vec![&approved_movie]),
            ("processing", vec![&approved_movie]),
            ("available", vec![]),
            ("unavailable", vec![&approved_movie, &pending_tv]),
        ] {
            let (s, page) = list_compat_requests(&app, &format!("take=10&filter={filter}")).await;
            assert_eq!(s, StatusCode::OK, "{filter}: {page}");
            let ids: Vec<&Value> = page["results"]
                .as_array()
                .unwrap()
                .iter()
                .map(|r| &r["id"])
                .collect();
            let want: Vec<&Value> = expected.iter().map(|r| &r["id"]).collect();
            assert_eq!(ids, want, "{filter}");
            assert_eq!(page["pageInfo"]["results"], want.len(), "{filter}");
        }

        let (s, second) = list_compat_requests(&app, "take=1&skip=1&filter=all").await;
        assert_eq!(s, StatusCode::OK, "{second}");
        assert_eq!(
            second["pageInfo"],
            json!({ "pages": 2, "pageSize": 1, "results": 2, "page": 2 })
        );
        assert_eq!(second["results"], json!([listed[1]]));
    }

    #[tokio::test]
    async fn seerr_compat_list_refuses_corrupt_records_without_inventing_fields() {
        let ctrl = Arc::new(SeerrCompatTestControl::new());
        let app = compat_app(ctrl.clone());
        let valid = approved_movie_record();

        let mut cases: Vec<(&str, Value)> = vec![
            ("non-object record", json!([valid.clone(), "req-1"])),
            ("empty record", json!([valid.clone(), {}])),
            ("reply without a request array", json!({ "ok": true })),
        ];
        let mut mutations = common_invalid_record_mutations();
        mutations.extend([
            ("unknown kind", "kind", Some(json!("hologram"))),
            ("non-string kind", "kind", Some(json!(1))),
        ]);
        for (label, key, replacement) in mutations {
            cases.push((
                label,
                json!([valid.clone(), with_field_override(&valid, key, replacement)]),
            ));
        }

        for (label, reply) in cases {
            *ctrl.list_reply.lock().unwrap() = Some(reply);
            // Filters that would exclude the corrupt row still refuse the whole list.
            for filter in ["all", "pending", "available"] {
                let (s, body) = list_compat_requests(&app, &format!("filter={filter}")).await;
                assert_eq!(
                    s,
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "{label} {filter}: {body}"
                );
                assert!(body.get("results").is_none(), "{label} {filter}: {body}");
                assert!(body.get("pageInfo").is_none(), "{label} {filter}: {body}");
                assert!(
                    body["message"]
                        .as_str()
                        .is_some_and(|m| m.contains("unmappable")),
                    "{label} {filter}: {body}"
                );
            }
        }

        // The untouched record still lists, so each refusal above comes from its one defect.
        *ctrl.list_reply.lock().unwrap() = Some(json!([valid]));
        let (s, body) = list_compat_requests(&app, "filter=all").await;
        assert_eq!(s, StatusCode::OK, "{body}");
        assert_eq!(body["pageInfo"]["results"], 1);
        assert_eq!(body["results"][0]["id"], valid["id"]);

        let (s, bad_filter) = list_compat_requests(&app, "filter=bogus").await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{bad_filter}");
    }

    #[tokio::test]
    async fn seerr_compat_unconfirmed_create_readback_and_retry_converges() {
        let ctrl = Arc::new(SeerrCompatTestControl::new());
        let app = compat_app_with_lan_bypass(ctrl.clone(), true);
        let submission = json!({
            "mediaType": "movie",
            "mediaId": 550,
            "is4k": true,
            "userId": 42,
            "requestedBy": "spoofed-actor"
        });
        let persisted = approved_movie_record();

        // Fail-closed auth on create & readback even when LAN bypass is enabled.
        for (method, uri, key, body) in [
            (
                "POST",
                "/seerr/api/v1/request",
                None,
                Some(submission.clone()),
            ),
            (
                "POST",
                "/seerr/api/v1/request",
                Some("admin-tok"),
                Some(submission.clone()),
            ),
            (
                "GET",
                "/seerr/api/v1/request?take=10&skip=0&filter=all",
                None,
                None,
            ),
        ] {
            let (s, _) = call_seerr(&app, method, uri, key, body).await;
            assert_eq!(s, StatusCode::UNAUTHORIZED, "{method} {uri}");
        }
        assert!(ctrl.submitted.lock().unwrap().is_empty());

        // First attempt returns an inconsistent status map, so the client gets an unconfirmed 500.
        *ctrl.create_reply.lock().unwrap() = Some(with_field_override(
            &persisted,
            "media_status",
            Some(json!("declined")),
        ));
        let (s, err_body) = post_compat_request(&app, submission.clone()).await;
        assert_eq!(s, StatusCode::INTERNAL_SERVER_ERROR, "{err_body}");
        assert!(err_body.get("id").is_none(), "{err_body}");
        assert!(err_body["message"]
            .as_str()
            .is_some_and(|m| m.contains("list requests before retrying")));

        // Client checks GET /request before retrying; nothing persisted yet.
        *ctrl.list_reply.lock().unwrap() = Some(json!([]));
        let (s, empty_list) = list_compat_requests(&app, "take=10&skip=0&filter=all").await;
        assert_eq!(s, StatusCode::OK, "{empty_list}");
        assert_eq!(empty_list["pageInfo"]["results"], 0);

        // Retry succeeds with the persisted record and matches subsequent list readback & re-add.
        *ctrl.create_reply.lock().unwrap() = Some(persisted.clone());
        let (s, created) = post_compat_request(&app, submission.clone()).await;
        assert_eq!(s, StatusCode::CREATED, "{created}");
        assert_eq!(created["id"], persisted["id"]);
        assert_eq!(created["status"], 2);
        assert_eq!(created["media"]["status"], 3);
        assert_eq!(created["is4k"], true);
        assert!(
            created.get("requestedBy").is_none(),
            "compat response must not invent a synthetic actor: {created}"
        );

        *ctrl.list_reply.lock().unwrap() = Some(json!([persisted.clone()]));
        let (s, readback) = list_compat_requests(&app, "take=10&skip=0&filter=all").await;
        assert_eq!(s, StatusCode::OK, "{readback}");
        assert_eq!(readback["results"][0], created);

        // Bearer token auth is accepted on request readback.
        let bearer_req = Request::builder()
            .method("GET")
            .uri("/seerr/api/v1/request?take=10&skip=0&filter=all")
            .header(header::AUTHORIZATION, "Bearer seerr-key-123")
            .body(Body::empty())
            .unwrap();
        let bearer_resp = app.clone().oneshot(bearer_req).await.unwrap();
        assert_eq!(bearer_resp.status(), StatusCode::OK);

        let (s, readded) = post_compat_request(&app, submission.clone()).await;
        assert_eq!(s, StatusCode::CREATED, "{readded}");
        assert_eq!(readded, created);

        // Idempotent replay with an unrelated or unmappable reply must fail closed without a synthetic/mismatched ID.
        let unrelated = json!({
            "id": "6f0c2a55-0b8e-4f3e-9d2a-000000000999",
            "kind": "movie",
            "title": "Other Film",
            "external_id": "tmdb:551",
            "requested_by": "pinned-requester",
            "status": "approved",
            "media_status": "processing",
            "tmdb_id": 551,
            "is_4k": true,
            "created_at": "2026-12-07T10:10:00Z"
        });
        for (label, bad_reply) in [
            ("unrelated tmdb_id on replay", unrelated),
            (
                "missing id on replay",
                with_field_override(&persisted, "id", None),
            ),
        ] {
            *ctrl.create_reply.lock().unwrap() = Some(bad_reply);
            let (s, replay_err) = post_compat_request(&app, submission.clone()).await;
            assert_eq!(
                s,
                StatusCode::INTERNAL_SERVER_ERROR,
                "{label}: {replay_err}"
            );
            assert!(replay_err.get("id").is_none(), "{label}: {replay_err}");
            assert!(replay_err.get("media").is_none(), "{label}: {replay_err}");
        }

        let submitted = ctrl.submitted.lock().unwrap();
        assert_eq!(submitted.len(), 5);
        for req_payload in submitted.iter() {
            assert!(
                req_payload.get("userId").is_none() && req_payload.get("requestedBy").is_none(),
                "client-supplied actor fields must not be forwarded: {req_payload}"
            );
        }
    }

    async fn post_with_headers(
        app: &axum::Router,
        uri: &str,
        extra_headers: &[(&str, &str)],
        body: Value,
    ) -> (StatusCode, Value) {
        let mut builder = Request::builder()
            .method("POST")
            .uri(uri)
            .header(header::CONTENT_TYPE, "application/json");
        for (name, value) in extra_headers {
            builder = builder.header(*name, *value);
        }
        let req = builder.body(Body::from(body.to_string())).unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let json_val = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, json_val)
    }

    #[tokio::test]
    async fn p08d_idempotency_key_carried_and_validated_across_native_and_compat_routes() {
        let ctrl = Arc::new(SeerrCompatTestControl::new());
        let app = compat_app(ctrl.clone());

        let native_body = json!({
            "kind": "movie",
            "title": "Dune",
            "tmdb_id": 438631,
            "id": "req-client-id-1",
            "request_id": "req-client-id-2",
        });
        let compat_body = json!({ "mediaType": "movie", "mediaId": 550 });

        // 1. No-key path remains unchanged on both native and compat routes.
        for (uri, auth_hdr, body) in [
            (
                "/api/v1/request",
                (header::AUTHORIZATION.as_str(), "Bearer admin-tok"),
                native_body.clone(),
            ),
            (
                "/api/v1/requests",
                (header::AUTHORIZATION.as_str(), "Bearer admin-tok"),
                native_body.clone(),
            ),
            (
                "/seerr/api/v1/request",
                ("X-Api-Key", "seerr-key-123"),
                compat_body.clone(),
            ),
        ] {
            let (s, resp) = post_with_headers(&app, uri, &[auth_hdr], body).await;
            assert_eq!(s, StatusCode::CREATED, "{uri}: {resp}");
        }
        {
            let submitted = ctrl.submitted.lock().unwrap();
            assert_eq!(submitted.len(), 3);
            for rec in submitted.iter() {
                assert!(rec.get("idempotency_key").is_none(), "{rec}");
            }
            assert_eq!(submitted[0]["requested_by"], "service:admin_token");
            assert_eq!(submitted[1]["requested_by"], "service:admin_token");
        }
        ctrl.submitted.lock().unwrap().clear();

        // 2. Idempotency-Key header is carried to backend idempotency_key across all three routes.
        for (uri, auth_hdr, body, key) in [
            (
                "/api/v1/request",
                (header::AUTHORIZATION.as_str(), "Bearer admin-tok"),
                native_body.clone(),
                "hdr-key-native-1",
            ),
            (
                "/api/v1/requests",
                (header::AUTHORIZATION.as_str(), "Bearer admin-tok"),
                native_body.clone(),
                "hdr-key-native-2",
            ),
            (
                "/seerr/api/v1/request",
                ("X-Api-Key", "seerr-key-123"),
                compat_body.clone(),
                "hdr-key-compat-1",
            ),
        ] {
            let (s, resp) =
                post_with_headers(&app, uri, &[auth_hdr, ("Idempotency-Key", key)], body).await;
            assert_eq!(s, StatusCode::CREATED, "{uri}: {resp}");
        }
        {
            let submitted = ctrl.submitted.lock().unwrap();
            assert_eq!(submitted.len(), 3);
            assert_eq!(submitted[0]["idempotency_key"], "hdr-key-native-1");
            assert_eq!(submitted[0]["id"], "req-client-id-1");
            assert_eq!(submitted[0]["request_id"], "req-client-id-2");
            assert_eq!(submitted[1]["idempotency_key"], "hdr-key-native-2");
            assert_eq!(submitted[2]["idempotency_key"], "hdr-key-compat-1");
        }
        ctrl.submitted.lock().unwrap().clear();

        // 3. Body idempotencyKey alias normalizes to idempotency_key and matching header succeeds.
        let mut native_alias = native_body.clone();
        native_alias["idempotencyKey"] = json!("alias-key-1");
        let (s, _) = post_with_headers(
            &app,
            "/api/v1/requests",
            &[(header::AUTHORIZATION.as_str(), "Bearer admin-tok")],
            native_alias,
        )
        .await;
        assert_eq!(s, StatusCode::CREATED);

        let mut compat_alias = compat_body.clone();
        compat_alias["idempotencyKey"] = json!("alias-key-2");
        let (s, _) = post_with_headers(
            &app,
            "/seerr/api/v1/request",
            &[
                ("X-Api-Key", "seerr-key-123"),
                ("Idempotency-Key", "alias-key-2"),
            ],
            compat_alias,
        )
        .await;
        assert_eq!(s, StatusCode::CREATED);

        let max_key = "k".repeat(255);
        for (uri, auth_hdr, body) in [
            (
                "/api/v1/request",
                (header::AUTHORIZATION.as_str(), "Bearer admin-tok"),
                native_body.clone(),
            ),
            (
                "/seerr/api/v1/request",
                ("X-Api-Key", "seerr-key-123"),
                compat_body.clone(),
            ),
        ] {
            let (s, _) = post_with_headers(
                &app,
                uri,
                &[auth_hdr, ("Idempotency-Key", max_key.as_str())],
                body,
            )
            .await;
            assert_eq!(s, StatusCode::CREATED, "255-byte key on {uri}");
        }
        {
            let submitted = ctrl.submitted.lock().unwrap();
            assert_eq!(submitted.len(), 4);
            assert_eq!(submitted[0]["idempotency_key"], "alias-key-1");
            assert!(submitted[0].get("idempotencyKey").is_none());
            assert_eq!(submitted[1]["idempotency_key"], "alias-key-2");
            assert_eq!(submitted[2]["idempotency_key"], max_key);
            assert_eq!(submitted[3]["idempotency_key"], max_key);
        }
        ctrl.submitted.lock().unwrap().clear();

        // 4. Reject too-long, empty/non-visible, duplicate headers, conflicts, non-string, and mixed aliases without leaking keys.
        let too_long = "x".repeat(256);
        let secret_a = "secret-idem-alpha";
        let secret_b = "secret-idem-beta";

        for (uri, auth_hdr, base_body) in [
            (
                "/api/v1/request",
                (header::AUTHORIZATION.as_str(), "Bearer admin-tok"),
                native_body.clone(),
            ),
            (
                "/api/v1/requests",
                (header::AUTHORIZATION.as_str(), "Bearer admin-tok"),
                native_body.clone(),
            ),
            (
                "/seerr/api/v1/request",
                ("X-Api-Key", "seerr-key-123"),
                compat_body.clone(),
            ),
        ] {
            // Too long (> 255 bytes)
            let (s, err) = post_with_headers(
                &app,
                uri,
                &[auth_hdr, ("Idempotency-Key", too_long.as_str())],
                base_body.clone(),
            )
            .await;
            assert_eq!(s, StatusCode::BAD_REQUEST, "too long on {uri}: {err}");
            assert!(!err.to_string().contains(&too_long), "{err}");

            // Empty / whitespace / non-visible header
            for bad_hdr in ["", "   ", "\t"] {
                let (s, err) = post_with_headers(
                    &app,
                    uri,
                    &[auth_hdr, ("Idempotency-Key", bad_hdr)],
                    base_body.clone(),
                )
                .await;
                assert_eq!(s, StatusCode::BAD_REQUEST, "empty/non-visible on {uri}");
                assert!(err.get("error").is_some(), "{err}");
            }

            // Duplicate header
            let (s, err) = post_with_headers(
                &app,
                uri,
                &[
                    auth_hdr,
                    ("Idempotency-Key", secret_a),
                    ("Idempotency-Key", secret_a),
                ],
                base_body.clone(),
            )
            .await;
            assert_eq!(s, StatusCode::BAD_REQUEST, "duplicate on {uri}: {err}");
            assert!(!err.to_string().contains(secret_a), "{err}");

            // Header / body conflict
            let mut conflict_body = base_body.clone();
            conflict_body["idempotency_key"] = json!(secret_b);
            let (s, err) = post_with_headers(
                &app,
                uri,
                &[auth_hdr, ("Idempotency-Key", secret_a)],
                conflict_body,
            )
            .await;
            assert_eq!(s, StatusCode::BAD_REQUEST, "conflict on {uri}: {err}");
            assert!(!err.to_string().contains(secret_a), "{err}");
            assert!(!err.to_string().contains(secret_b), "{err}");

            // Non-string JSON key
            let mut non_string_body = base_body.clone();
            non_string_body["idempotency_key"] = json!(12345);
            let (s, _) = post_with_headers(&app, uri, &[auth_hdr], non_string_body).await;
            assert_eq!(s, StatusCode::BAD_REQUEST, "non-string on {uri}");

            // Mixed aliases in body
            let mut mixed_body = base_body.clone();
            mixed_body["idempotency_key"] = json!(secret_a);
            mixed_body["idempotencyKey"] = json!(secret_a);
            let (s, err) = post_with_headers(&app, uri, &[auth_hdr], mixed_body).await;
            assert_eq!(s, StatusCode::BAD_REQUEST, "mixed aliases on {uri}: {err}");
            assert!(!err.to_string().contains(secret_a), "{err}");
        }

        assert!(
            ctrl.submitted.lock().unwrap().is_empty(),
            "rejected requests must not reach backend submit_request"
        );
    }

    #[tokio::test]
    async fn seerr_compat_request_count_and_detail_stay_consistent_with_list() {
        let ctrl = Arc::new(SeerrCompatTestControl::new());
        let app = compat_app(ctrl.clone());

        let pending_tv = persisted_record(json!({
            "id": "req-cnt-1",
            "kind": "tv",
            "title": "Pending Show",
            "external_id": "tmdb:1001",
            "requested_by": "user-1",
            "status": "pending",
            "media_status": "pending",
            "season_numbers": [1],
            "is_4k": false,
            "created_at": "2026-12-08T01:00:00Z",
            "updated_at": "2026-12-08T01:00:00Z"
        }));
        let approved_pending_movie = persisted_record(json!({
            "id": "req-cnt-2",
            "kind": "movie",
            "title": "Approved Pending Film",
            "tmdb_id": 1002,
            "requested_by": "user-1",
            "status": "approved",
            "media_status": "pending",
            "is_4k": false,
            "created_at": "2026-12-08T02:00:00Z",
            "updated_at": "2026-12-08T02:00:00Z"
        }));
        let approved_processing_tv = persisted_record(json!({
            "id": "req-cnt-3",
            "kind": "tv",
            "title": "Processing Show",
            "tmdb_id": 1003,
            "requested_by": "user-1",
            "status": "approved",
            "media_status": "processing",
            "season_numbers": [1, 2],
            "is_4k": true,
            "created_at": "2026-12-08T03:00:00Z",
            "updated_at": "2026-12-08T03:00:00Z"
        }));
        let approved_partial_tv = persisted_record(json!({
            "id": "req-cnt-4",
            "kind": "tv",
            "title": "Partial Show",
            "tmdb_id": 1004,
            "requested_by": "user-1",
            "status": "approved",
            "media_status": "partially_available",
            "season_numbers": [1, 2],
            "is_4k": false,
            "created_at": "2026-12-08T04:00:00Z",
            "updated_at": "2026-12-08T04:00:00Z"
        }));
        let approved_available_movie = persisted_record(json!({
            "id": "req-cnt-5",
            "kind": "movie",
            "title": "Available Film",
            "tmdb_id": 1005,
            "requested_by": "user-1",
            "status": "approved",
            "media_status": "available",
            "plex_rating_key": "9901",
            "is_4k": true,
            "created_at": "2026-12-08T05:00:00Z",
            "updated_at": "2026-12-08T05:00:00Z"
        }));
        let declined_movie = persisted_record(json!({
            "id": "req-cnt-6",
            "kind": "movie",
            "title": "Declined Film",
            "tmdb_id": 1006,
            "requested_by": "user-1",
            "status": "declined",
            "media_status": "declined",
            "is_4k": false,
            "created_at": "2026-12-08T06:00:00Z",
            "updated_at": "2026-12-08T06:00:00Z"
        }));
        // Non-Seerr native record must be omitted from total, list, and detail.
        let native_music = persisted_record(json!({
            "id": "req-cnt-music",
            "kind": "music",
            "title": "Native Album",
            "external_id": "musicbrainz:5b11f4ce-a62d-471e-81fc-a69a8278c7da",
            "requested_by": "user-1",
            "status": "approved",
            "media_status": "available",
            "created_at": "2026-12-08T07:00:00Z",
            "updated_at": "2026-12-08T07:00:00Z"
        }));

        *ctrl.list_reply.lock().unwrap() = Some(json!([
            pending_tv,
            approved_pending_movie,
            approved_processing_tv,
            approved_partial_tv,
            approved_available_movie,
            declined_movie,
            native_music
        ]));

        let (s, counts) = call_seerr(
            &app,
            "GET",
            "/seerr/api/v1/request/count",
            Some("seerr-key-123"),
            None,
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{counts}");
        assert_eq!(
            counts,
            json!({
                "total": 6,
                "movie": 3,
                "tv": 3,
                "pending": 1,
                "approved": 4,
                "declined": 1,
                "processing": 3,
                "available": 1,
                "completed": 0,
            })
        );

        let (s, list_body) = list_compat_requests(&app, "take=20&skip=0&filter=all").await;
        assert_eq!(s, StatusCode::OK, "{list_body}");
        assert_eq!(list_body["pageInfo"]["results"], counts["total"]);

        for listed_item in list_body["results"].as_array().unwrap() {
            let id = listed_item["id"].as_str().unwrap();
            let (s, detail) = call_seerr(
                &app,
                "GET",
                &format!("/seerr/api/v1/request/{id}"),
                Some("seerr-key-123"),
                None,
            )
            .await;
            assert_eq!(s, StatusCode::OK, "{id}: {detail}");
            assert_eq!(&detail, listed_item, "detail must match list item for {id}");
        }

        // Omitted native music record and missing valid ID both return 404.
        for missing_id in ["req-cnt-music", "req-does-not-exist"] {
            let (s, _) = call_seerr(
                &app,
                "GET",
                &format!("/seerr/api/v1/request/{missing_id}"),
                Some("seerr-key-123"),
                None,
            )
            .await;
            assert_eq!(s, StatusCode::NOT_FOUND, "{missing_id}");
        }
    }

    #[tokio::test]
    async fn seerr_compat_request_count_and_detail_enforce_auth_and_module_access() {
        let ctrl = Arc::new(SeerrCompatTestControl::new());
        let app = compat_app_with_lan_bypass(ctrl.clone(), true);

        // Unauthenticated or wrong token fails closed with 401 even when LAN bypass is enabled.
        for uri in [
            "/seerr/api/v1/request/count",
            "/seerr/api/v1/request/req-movie-1",
        ] {
            for key in [None, Some("admin-tok"), Some("wrong-key")] {
                let (s, _) = call_seerr(&app, "GET", uri, key, None).await;
                assert_eq!(s, StatusCode::UNAUTHORIZED, "{uri} key={key:?}");
            }
        }

        // Valid key succeeds while Requests module is enabled.
        let (s, _) = call_seerr(
            &app,
            "GET",
            "/seerr/api/v1/request/count",
            Some("seerr-key-123"),
            None,
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        let (s, _) = call_seerr(
            &app,
            "GET",
            "/seerr/api/v1/request/req-movie-1",
            Some("seerr-key-123"),
            None,
        )
        .await;
        assert_eq!(s, StatusCode::OK);

        // Lost module access fails closed across list, count, and detail.
        *ctrl.requests_enabled.lock().unwrap() = false;
        for uri in [
            "/seerr/api/v1/request?take=10&filter=all",
            "/seerr/api/v1/request/count",
            "/seerr/api/v1/request/req-movie-1",
        ] {
            let (s, body) = call_seerr(&app, "GET", uri, Some("seerr-key-123"), None).await;
            assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE, "{uri}: {body}");
            assert!(body.get("results").is_none(), "{uri}: {body}");
            assert!(body.get("total").is_none(), "{uri}: {body}");
            assert!(body.get("id").is_none(), "{uri}: {body}");
        }
    }

    #[tokio::test]
    async fn seerr_compat_request_count_and_detail_reject_corrupt_duplicate_and_malformed_inputs() {
        let ctrl = Arc::new(SeerrCompatTestControl::new());
        let app = compat_app(ctrl.clone());
        let valid = approved_movie_record();
        let valid_id = valid["id"].as_str().unwrap();

        // Corrupt row in snapshot fails count and detail even when targeting the valid row.
        let corrupt = with_field_override(&valid, "media_status", Some(json!("bogus")));
        *ctrl.list_reply.lock().unwrap() = Some(json!([valid.clone(), corrupt]));
        for uri in [
            "/seerr/api/v1/request/count".to_string(),
            format!("/seerr/api/v1/request/{valid_id}"),
        ] {
            let (s, body) = call_seerr(&app, "GET", &uri, Some("seerr-key-123"), None).await;
            assert_eq!(s, StatusCode::INTERNAL_SERVER_ERROR, "{uri}: {body}");
            assert!(body.get("total").is_none(), "{uri}: {body}");
            assert!(body.get("id").is_none(), "{uri}: {body}");
        }

        // Duplicate mapped IDs fail closed across list, count, and detail.
        let dup_a = json!({
            "id": 42,
            "kind": "movie",
            "tmdb_id": 550,
            "status": "approved",
            "media_status": "processing",
            "created_at": "2026-12-08T10:00:00Z"
        });
        let dup_b = json!({
            "id": "42",
            "kind": "movie",
            "tmdb_id": 551,
            "status": "approved",
            "media_status": "available",
            "created_at": "2026-12-08T11:00:00Z"
        });
        *ctrl.list_reply.lock().unwrap() = Some(json!([dup_a, dup_b]));
        for uri in [
            "/seerr/api/v1/request?take=10&filter=all",
            "/seerr/api/v1/request/count",
            "/seerr/api/v1/request/42",
        ] {
            let (s, body) = call_seerr(&app, "GET", uri, Some("seerr-key-123"), None).await;
            assert_eq!(s, StatusCode::INTERNAL_SERVER_ERROR, "{uri}: {body}");
        }

        // Malformed requestId and scope-broadening query params are rejected with 400 without leaking input.
        *ctrl.list_reply.lock().unwrap() = Some(json!([valid.clone()]));
        for bad_id in [
            "0",
            "-1",
            "req*1",
            "req,2",
            "..",
            "req%201",
            &"x".repeat(129),
        ] {
            let (s, body) = call_seerr(
                &app,
                "GET",
                &format!("/seerr/api/v1/request/{bad_id}"),
                Some("seerr-key-123"),
                None,
            )
            .await;
            assert_eq!(s, StatusCode::BAD_REQUEST, "{bad_id}: {body}");
            assert!(!body.to_string().contains(bad_id), "{bad_id}: {body}");
        }

        for bad_uri in [
            "/seerr/api/v1/request/count?userId=1",
            "/seerr/api/v1/request/count?requestedBy=admin&all=true",
            &format!("/seerr/api/v1/request/{valid_id}?scope=all"),
            "/seerr/api/v1/request?requestedBy=2",
        ] {
            let (s, body) = call_seerr(&app, "GET", bad_uri, Some("seerr-key-123"), None).await;
            assert_eq!(s, StatusCode::BAD_REQUEST, "{bad_uri}: {body}");
            assert!(!body.to_string().contains("userId"), "{bad_uri}: {body}");
            assert!(
                !body.to_string().contains("requestedBy"),
                "{bad_uri}: {body}"
            );
        }
    }

    #[tokio::test]
    async fn seerr_compat_request_snapshot_supports_over_500_records_pagination_and_lookup() {
        let ctrl = Arc::new(SeerrCompatTestControl::new());
        let app = compat_app(ctrl.clone());

        let total_records = 550usize;
        let records: Vec<Value> = (1..=total_records)
            .map(|i| {
                let ts = format!(
                    "2026-12-{:02}T{:02}:{:02}:{:02}Z",
                    1 + (i / 600),
                    (i / 3600) % 24,
                    (i / 60) % 60,
                    i % 60
                );
                let is_tv = i % 2 == 0;
                persisted_record(json!({
                    "id": format!("req-bulk-{i:04}"),
                    "kind": if is_tv { "tv" } else { "movie" },
                    "title": format!("Item {i}"),
                    "tmdb_id": 10_000 + i as u64,
                    "requested_by": "bulk-user",
                    "status": "approved",
                    "media_status": if i % 5 == 0 { "available" } else { "processing" },
                    "is_4k": i % 3 == 0,
                    "created_at": ts,
                    "updated_at": ts
                }))
            })
            .collect();
        *ctrl.list_reply.lock().unwrap() = Some(Value::Array(records));

        let (s, counts) = call_seerr(
            &app,
            "GET",
            "/seerr/api/v1/request/count",
            Some("seerr-key-123"),
            None,
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{counts}");
        assert_eq!(counts["total"], 550);
        assert_eq!(counts["movie"], 275);
        assert_eq!(counts["tv"], 275);
        assert_eq!(counts["approved"], 550);
        assert_eq!(counts["available"], 110);
        assert_eq!(counts["processing"], 440);
        assert_eq!(counts["completed"], 0);

        let (s, last_page) = list_compat_requests(&app, "take=50&skip=500&filter=all").await;
        assert_eq!(s, StatusCode::OK, "{last_page}");
        assert_eq!(
            last_page["pageInfo"],
            json!({ "pages": 11, "pageSize": 50, "results": 550, "page": 11 })
        );
        let slice = last_page["results"].as_array().unwrap();
        assert_eq!(slice.len(), 50);
        assert_eq!(slice.last().unwrap()["id"], "req-bulk-0001");

        for target_id in ["req-bulk-0550", "req-bulk-0001"] {
            let (s, detail) = call_seerr(
                &app,
                "GET",
                &format!("/seerr/api/v1/request/{target_id}"),
                Some("seerr-key-123"),
                None,
            )
            .await;
            assert_eq!(s, StatusCode::OK, "{target_id}: {detail}");
            assert_eq!(detail["id"], target_id);
        }
    }

    async fn send_seerr_raw(
        app: &axum::Router,
        method: &str,
        uri: &str,
        headers: &[(&str, &str)],
        raw_body: Option<&str>,
    ) -> (StatusCode, Value) {
        let mut builder = Request::builder().method(method).uri(uri);
        for (k, v) in headers {
            builder = builder.header(*k, *v);
        }
        let req = if let Some(b) = raw_body {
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
    async fn seerr_compat_request_decision_approve_decline_replay_and_conflict() {
        let ctrl = Arc::new(SeerrCompatTestControl::new());
        let app = compat_app(ctrl.clone());

        let pending_movie = persisted_record(json!({
            "id": "req-dec-1",
            "kind": "movie",
            "title": "Pending Film",
            "tmdb_id": 550,
            "requested_by": "alice",
            "status": "pending",
            "media_status": "pending",
            "is_4k": false,
            "created_at": "2026-12-10T01:00:00Z",
            "updated_at": "2026-12-10T01:00:00Z"
        }));
        let pending_tv = persisted_record(json!({
            "id": "req-dec-2",
            "kind": "tv",
            "title": "Pending Show",
            "tmdb_id": 95396,
            "requested_by": "bob",
            "status": "pending",
            "media_status": "pending",
            "season_numbers": [1, 2],
            "is_4k": true,
            "created_at": "2026-12-10T02:00:00Z",
            "updated_at": "2026-12-10T02:00:00Z"
        }));
        let failed_movie = persisted_record(json!({
            "id": "req-dec-3",
            "kind": "movie",
            "title": "Failed Film",
            "tmdb_id": 603,
            "requested_by": "carol",
            "status": "failed",
            "media_status": "failed",
            "created_at": "2026-12-10T03:00:00Z",
            "updated_at": "2026-12-10T03:00:00Z"
        }));
        let native_music = persisted_record(json!({
            "id": "req-dec-music",
            "kind": "music",
            "title": "Native Album",
            "external_id": "musicbrainz:5b11f4ce-a62d-471e-81fc-a69a8278c7da",
            "requested_by": "dave",
            "status": "pending",
            "media_status": "pending",
            "created_at": "2026-12-10T04:00:00Z",
            "updated_at": "2026-12-10T04:00:00Z"
        }));
        *ctrl.list_reply.lock().unwrap() = Some(json!([
            pending_movie,
            pending_tv,
            failed_movie,
            native_music
        ]));

        let admin_hdrs = [
            (header::AUTHORIZATION.as_str(), "Bearer admin-tok"),
            ("X-Api-Key", "seerr-key-123"),
        ];

        // 1. Approve pending movie returns 200 with projected MediaRequest matching GET detail.
        let (s, approved) = send_seerr_raw(
            &app,
            "POST",
            "/seerr/api/v1/request/req-dec-1/approve",
            &admin_hdrs,
            None,
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{approved}");
        assert_eq!(approved["id"], "req-dec-1");
        assert_eq!(approved["status"], 2);
        assert_eq!(approved["type"], "movie");
        assert_eq!(approved["media"]["tmdbId"], 550);
        assert_eq!(approved["media"]["status"], 3);
        let (s_get, detail) = call_seerr(
            &app,
            "GET",
            "/seerr/api/v1/request/req-dec-1",
            Some("seerr-key-123"),
            None,
        )
        .await;
        assert_eq!(s_get, StatusCode::OK);
        assert_eq!(approved, detail);
        assert_eq!(
            ctrl.approved_calls.lock().unwrap().as_slice(),
            ["req-dec-1"]
        );

        // 2. Replay approve returns 200 with no duplicate ControlPlane mutation.
        let (s, replay_approve) = send_seerr_raw(
            &app,
            "POST",
            "/seerr/api/v1/request/req-dec-1/approve",
            &admin_hdrs,
            Some("{}"),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{replay_approve}");
        assert_eq!(replay_approve, approved);
        assert_eq!(ctrl.approved_calls.lock().unwrap().len(), 1);

        // 3. Declining an already approved request returns 409 Conflict with no mutation.
        let (s, _) = send_seerr_raw(
            &app,
            "POST",
            "/seerr/api/v1/request/req-dec-1/decline",
            &admin_hdrs,
            None,
        )
        .await;
        assert_eq!(s, StatusCode::CONFLICT);
        assert!(ctrl.declined_calls.lock().unwrap().is_empty());

        // 4. Decline pending TV request returns 200 projected MediaRequest.
        let (s, declined) = send_seerr_raw(
            &app,
            "POST",
            "/seerr/api/v1/request/req-dec-2/decline",
            &admin_hdrs,
            Some("{}"),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{declined}");
        assert_eq!(declined["id"], "req-dec-2");
        assert_eq!(declined["status"], 3);
        assert_eq!(declined["type"], "tv");
        assert_eq!(declined["is4k"], true);
        assert_eq!(declined["media"]["tmdbId"], 95396);
        assert_eq!(declined["media"]["status"], 1);
        assert_eq!(
            declined["seasons"],
            json!([{ "seasonNumber": 1 }, { "seasonNumber": 2 }])
        );
        assert_eq!(
            ctrl.declined_calls.lock().unwrap().as_slice(),
            ["req-dec-2"]
        );

        // 5. Replay decline returns 200 with no duplicate mutation.
        let (s, replay_decline) = send_seerr_raw(
            &app,
            "POST",
            "/seerr/api/v1/request/req-dec-2/decline",
            &admin_hdrs,
            None,
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{replay_decline}");
        assert_eq!(replay_decline, declined);
        assert_eq!(ctrl.declined_calls.lock().unwrap().len(), 1);

        // 6. Conflicting transitions return 409.
        for uri in [
            "/seerr/api/v1/request/req-dec-2/approve",
            "/seerr/api/v1/request/req-dec-3/approve",
            "/seerr/api/v1/request/req-dec-3/decline",
        ] {
            let (s, _) = send_seerr_raw(&app, "POST", uri, &admin_hdrs, None).await;
            assert_eq!(s, StatusCode::CONFLICT, "{uri}");
        }

        // 7. Missing or non-Seerr native record returns 404.
        for uri in [
            "/seerr/api/v1/request/req-missing/approve",
            "/seerr/api/v1/request/req-dec-music/approve",
        ] {
            let (s, _) = send_seerr_raw(&app, "POST", uri, &admin_hdrs, None).await;
            assert_eq!(s, StatusCode::NOT_FOUND, "{uri}");
        }

        // 8. Invalid path, query, or spoofed/malformed body returns 400 without mutation.
        let prev_approved = ctrl.approved_calls.lock().unwrap().len();
        let prev_declined = ctrl.declined_calls.lock().unwrap().len();
        for (uri, body) in [
            ("/seerr/api/v1/request/0/approve", None),
            ("/seerr/api/v1/request/-1/decline", None),
            ("/seerr/api/v1/request/req*1/approve", None),
            ("/seerr/api/v1/request/req-dec-1/pending", None),
            ("/seerr/api/v1/request/req-dec-1/APPROVE", None),
            ("/seerr/api/v1/request/req-dec-1/approve?scope=all", None),
            ("/seerr/api/v1/request/req-dec-1/approve", Some("not-json")),
            ("/seerr/api/v1/request/req-dec-1/approve", Some("[1]")),
            (
                "/seerr/api/v1/request/req-dec-1/approve",
                Some(r#"{"approved_by":"attacker"}"#),
            ),
            (
                "/seerr/api/v1/request/req-dec-1/decline",
                Some(r#"{"__action":"decline_request"}"#),
            ),
        ] {
            let (s, err_body) = send_seerr_raw(&app, "POST", uri, &admin_hdrs, body).await;
            assert_eq!(
                s,
                StatusCode::BAD_REQUEST,
                "{uri} body={body:?}: {err_body}"
            );
        }
        assert_eq!(ctrl.approved_calls.lock().unwrap().len(), prev_approved);
        assert_eq!(ctrl.declined_calls.lock().unwrap().len(), prev_declined);

        // 9. Disabled Requests module fails closed with 503.
        *ctrl.requests_enabled.lock().unwrap() = false;
        let (s, _) = send_seerr_raw(
            &app,
            "POST",
            "/seerr/api/v1/request/req-dec-1/approve",
            &admin_hdrs,
            None,
        )
        .await;
        assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn seerr_compat_request_decision_enforces_admin_token_only_auth_isolation() {
        let ctrl = Arc::new(SeerrCompatTestControl::new());
        *ctrl.list_reply.lock().unwrap() = Some(json!([persisted_record(json!({
            "id": "req-auth-1",
            "kind": "movie",
            "title": "Auth Film",
            "tmdb_id": 550,
            "requested_by": "alice",
            "status": "pending",
            "media_status": "pending",
            "created_at": "2026-12-10T01:00:00Z",
            "updated_at": "2026-12-10T01:00:00Z"
        }))]));
        let app = compat_app_with_lan_bypass(ctrl.clone(), true);

        // Unauthenticated or wrong key -> 401.
        for hdrs in [
            vec![],
            vec![("X-Api-Key", "wrong-key")],
            vec![(header::AUTHORIZATION.as_str(), "Bearer wrong-tok")],
        ] {
            let (s, _) = send_seerr_raw(
                &app,
                "POST",
                "/seerr/api/v1/request/req-auth-1/approve",
                &hdrs,
                None,
            )
            .await;
            assert_eq!(s, StatusCode::UNAUTHORIZED, "{hdrs:?}");
        }

        // Ordinary compatibility key (principal None) -> 403.
        for (uri, hdrs) in [
            (
                "/seerr/api/v1/request/req-auth-1/approve",
                vec![("X-Api-Key", "seerr-key-123")],
            ),
            (
                "/seerr/api/v1/request/req-auth-1/decline?apikey=seerr-key-123",
                vec![],
            ),
        ] {
            let (s, _) = send_seerr_raw(&app, "POST", uri, &hdrs, None).await;
            assert_eq!(s, StatusCode::FORBIDDEN, "compat key must be forbidden");
        }

        // LAN bypass principal (with compat key) -> 403.
        let (bypass_hdr, bypass_val) = crate::internal_lan_bypass_header();
        let (s, _) = send_seerr_raw(
            &app,
            "POST",
            "/seerr/api/v1/request/req-auth-1/approve",
            &[(bypass_hdr, bypass_val), ("X-Api-Key", "seerr-key-123")],
            None,
        )
        .await;
        assert_eq!(s, StatusCode::FORBIDDEN, "lan_bypass must be forbidden");

        // Session principals (requester and even admin session) -> 403.
        for sess in ["sess-req", "sess-admin"] {
            let cookie = format!("monarr_session={sess}");
            let (s, _) = send_seerr_raw(
                &app,
                "POST",
                "/seerr/api/v1/request/req-auth-1/approve",
                &[("Cookie", cookie.as_str())],
                None,
            )
            .await;
            assert_eq!(s, StatusCode::FORBIDDEN, "session {sess} must be forbidden");
        }

        assert!(ctrl.approved_calls.lock().unwrap().is_empty());
        assert!(ctrl.declined_calls.lock().unwrap().is_empty());

        // Verified admin_token succeeds.
        let (s, approved) = send_seerr_raw(
            &app,
            "POST",
            "/seerr/api/v1/request/req-auth-1/approve",
            &[
                (header::AUTHORIZATION.as_str(), "Bearer admin-tok"),
                ("X-Api-Key", "seerr-key-123"),
            ],
            None,
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{approved}");
        assert_eq!(approved["status"], 2);
        assert_eq!(
            ctrl.approved_calls.lock().unwrap().as_slice(),
            ["req-auth-1"]
        );
    }

    #[tokio::test]
    async fn seerr_compat_request_decision_rejects_unconfigured_admin_token_and_compat_bearer() {
        let ctrl = Arc::new(SeerrCompatTestControl::new());
        *ctrl.list_reply.lock().unwrap() = Some(json!([persisted_record(json!({
            "id": "req-auth-2",
            "kind": "movie",
            "title": "Decision Guard Film",
            "tmdb_id": 550,
            "requested_by": "alice",
            "status": "pending",
            "media_status": "pending",
            "created_at": "2026-12-10T01:00:00Z",
            "updated_at": "2026-12-10T01:00:00Z"
        }))]));

        // 1. No configured web.auth_token (None or whitespace): fallback admin_token must not
        //    authorize decision routes, even via compat Bearer or X-Api-Key.
        for empty_token in [None, Some(SecretString::new("   "))] {
            let no_admin_app = build_router(
                WebAppState {
                    cfg: WebConfig {
                        auth_token: empty_token,
                        seerr_compat_api_key: Some(SecretString::new("seerr-key-123")),
                        ..Default::default()
                    },
                    control: ctrl.clone(),
                    mcp: None,
                    events: EventBus::new(8),
                },
                None,
            );
            for hdrs in [
                vec![(header::AUTHORIZATION.as_str(), "Bearer seerr-key-123")],
                vec![("X-Api-Key", "seerr-key-123")],
                vec![
                    (header::AUTHORIZATION.as_str(), "Bearer seerr-key-123"),
                    ("X-Api-Key", "seerr-key-123"),
                ],
            ] {
                let (s, _) = send_seerr_raw(
                    &no_admin_app,
                    "POST",
                    "/seerr/api/v1/request/req-auth-2/approve",
                    &hdrs,
                    None,
                )
                .await;
                assert_eq!(
                    s,
                    StatusCode::FORBIDDEN,
                    "decision must be forbidden without configured auth_token: {hdrs:?}"
                );
            }
        }

        // 2. Configured web.auth_token: compat-only Bearer, query/header substitute, duplicate
        //    Authorization headers, and mixed session+token are rejected; exact admin Bearer succeeds.
        let app = compat_app(ctrl.clone());
        for (uri, hdrs) in [
            (
                "/seerr/api/v1/request/req-auth-2/approve",
                vec![(header::AUTHORIZATION.as_str(), "Bearer seerr-key-123")],
            ),
            (
                "/seerr/api/v1/request/req-auth-2/approve?apikey=admin-tok",
                vec![("X-Api-Key", "seerr-key-123")],
            ),
            (
                "/seerr/api/v1/request/req-auth-2/approve",
                vec![
                    (header::AUTHORIZATION.as_str(), "Bearer admin-tok"),
                    (header::AUTHORIZATION.as_str(), "Bearer admin-tok"),
                    ("X-Api-Key", "seerr-key-123"),
                ],
            ),
            (
                "/seerr/api/v1/request/req-auth-2/approve",
                vec![
                    ("Cookie", "monarr_session=sess-admin"),
                    (header::AUTHORIZATION.as_str(), "Bearer admin-tok"),
                    ("X-Api-Key", "seerr-key-123"),
                ],
            ),
        ] {
            let (s, _) = send_seerr_raw(&app, "POST", uri, &hdrs, None).await;
            assert_eq!(s, StatusCode::FORBIDDEN, "{uri} {hdrs:?}");
        }
        assert!(ctrl.approved_calls.lock().unwrap().is_empty());
        assert!(ctrl.declined_calls.lock().unwrap().is_empty());

        let (s, approved) = send_seerr_raw(
            &app,
            "POST",
            "/seerr/api/v1/request/req-auth-2/approve",
            &[
                (header::AUTHORIZATION.as_str(), "Bearer admin-tok"),
                ("X-Api-Key", "seerr-key-123"),
            ],
            None,
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{approved}");
        assert_eq!(approved["status"], 2);
        assert_eq!(
            ctrl.approved_calls.lock().unwrap().as_slice(),
            ["req-auth-2"]
        );
    }

    #[tokio::test]
    async fn p08e_seerr_request_list_supports_teleseerr_query_sort_direction_media_type_and_tie_break(
    ) {
        let ctrl = Arc::new(SeerrCompatTestControl::new());
        let app = compat_app(ctrl.clone());

        // Created order: r1 (01:00Z), r2 (02:00Z, tie), r3 (02:00Z, tie), r4 (03:00+02:00 == 01:00Z? No, 05:00+02:00 == 03:00Z).
        // Modified order: r1 updated latest (08:00Z), r4 (07:00Z), r3 (04:00Z), r2 (04:00Z, tie).
        let r1 = persisted_record(json!({
            "id": "req-sort-a",
            "kind": "movie",
            "title": "Movie A",
            "tmdb_id": 101,
            "requested_by": "alice",
            "status": "approved",
            "media_status": "available",
            "created_at": "2026-12-10T01:00:00Z",
            "updated_at": "2026-12-10T08:00:00Z"
        }));
        let r2 = persisted_record(json!({
            "id": "req-sort-b",
            "kind": "tv",
            "title": "Show B",
            "tmdb_id": 102,
            "requested_by": "alice",
            "status": "pending",
            "media_status": "pending",
            "season_numbers": [1],
            "created_at": "2026-12-10T02:00:00Z",
            "updated_at": "2026-12-10T04:00:00Z"
        }));
        let r3 = persisted_record(json!({
            "id": "req-sort-c",
            "kind": "movie",
            "title": "Movie C",
            "tmdb_id": 103,
            "requested_by": "alice",
            "status": "approved",
            "media_status": "processing",
            "created_at": "2026-12-10T02:00:00Z",
            "updated_at": "2026-12-10T04:00:00Z"
        }));
        // +02:00 offset: 05:00+02:00 == 03:00Z (newest created_at), 09:00+02:00 == 07:00Z.
        let r4 = json!({
            "id": "req-sort-d",
            "kind": "tv",
            "title": "Show D",
            "tmdb_id": 104,
            "requested_by": "alice",
            "status": "approved",
            "media_status": "available",
            "created_at": "2026-12-10T05:00:00+02:00",
            "updated_at": "2026-12-10T09:00:00+02:00"
        });

        let ids_of = |body: &Value| -> Vec<String> {
            body["results"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v["id"].as_str().unwrap().to_string())
                .collect()
        };

        // Reversed vs forward input order must yield identical deterministic tie-breaks.
        for input in [
            vec![r1.clone(), r2.clone(), r3.clone(), r4.clone()],
            vec![r4.clone(), r3.clone(), r2.clone(), r1.clone()],
        ] {
            *ctrl.list_reply.lock().unwrap() = Some(Value::Array(input));

            // Actual pinned Teleseerr query shape: take, skip, sort=added, sortDirection=desc.
            let (s, page1) =
                list_compat_requests(&app, "take=2&skip=0&sort=added&sortDirection=desc").await;
            assert_eq!(s, StatusCode::OK, "{page1}");
            assert_eq!(ids_of(&page1), vec!["req-sort-d", "req-sort-b"]);
            assert_eq!(page1["pageInfo"]["results"], 4);
            assert_eq!(page1["pageInfo"]["pages"], 2);

            let (s, page2) =
                list_compat_requests(&app, "take=2&skip=2&sort=added&sortDirection=desc").await;
            assert_eq!(s, StatusCode::OK, "{page2}");
            assert_eq!(ids_of(&page2), vec!["req-sort-c", "req-sort-a"]);

            // Default sort/direction matches sort=added&sortDirection=desc.
            let (s, default_list) = list_compat_requests(&app, "take=10&skip=0").await;
            assert_eq!(s, StatusCode::OK, "{default_list}");
            assert_eq!(
                ids_of(&default_list),
                vec!["req-sort-d", "req-sort-b", "req-sort-c", "req-sort-a"]
            );

            // sort=added&sortDirection=asc.
            let (s, added_asc) =
                list_compat_requests(&app, "take=10&skip=0&sort=added&sortDirection=asc").await;
            assert_eq!(s, StatusCode::OK, "{added_asc}");
            assert_eq!(
                ids_of(&added_asc),
                vec!["req-sort-a", "req-sort-b", "req-sort-c", "req-sort-d"]
            );

            // sort=modified preserves default desc direction when sortDirection is omitted.
            let (s, mod_default) = list_compat_requests(&app, "take=10&skip=0&sort=modified").await;
            assert_eq!(s, StatusCode::OK, "{mod_default}");
            assert_eq!(
                ids_of(&mod_default),
                vec!["req-sort-a", "req-sort-d", "req-sort-b", "req-sort-c"]
            );

            let (s, mod_asc) =
                list_compat_requests(&app, "take=10&skip=0&sort=modified&sortDirection=asc").await;
            assert_eq!(s, StatusCode::OK, "{mod_asc}");
            assert_eq!(
                ids_of(&mod_asc),
                vec!["req-sort-b", "req-sort-c", "req-sort-d", "req-sort-a"]
            );
        }

        // mediaType filter combined with filter, sort, and pagination.
        let (s, movies_available) = list_compat_requests(
            &app,
            "take=10&skip=0&sort=added&sortDirection=asc&mediaType=movie&filter=available",
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{movies_available}");
        assert_eq!(ids_of(&movies_available), vec!["req-sort-a"]);
        assert_eq!(movies_available["pageInfo"]["results"], 1);

        let (s, tv_all) = list_compat_requests(
            &app,
            "take=10&skip=0&sort=modified&sortDirection=desc&mediaType=tv&filter=all",
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{tv_all}");
        assert_eq!(ids_of(&tv_all), vec!["req-sort-d", "req-sort-b"]);
        assert_eq!(tv_all["pageInfo"]["results"], 2);

        let (s, all_media) = list_compat_requests(
            &app,
            "take=10&skip=0&sort=added&sortDirection=desc&mediaType=all",
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{all_media}");
        assert_eq!(all_media["pageInfo"]["results"], 4);
    }

    #[tokio::test]
    async fn p08e_seerr_request_list_rejects_invalid_duplicate_and_unauthorized_inputs() {
        let ctrl = Arc::new(SeerrCompatTestControl::new());
        let app = compat_app_with_lan_bypass(ctrl.clone(), true);

        // Unauthorized on actual Teleseerr query shape (even with LAN bypass enabled).
        let teleseerr_uri = "/seerr/api/v1/request?take=20&skip=0&sort=added&sortDirection=desc";
        for key in [None, Some("wrong-key"), Some("admin-tok")] {
            let (s, _) = call_seerr(&app, "GET", teleseerr_uri, key, None).await;
            assert_eq!(s, StatusCode::UNAUTHORIZED, "key={key:?}");
        }
        let (s, _) = send_seerr_raw(
            &app,
            "GET",
            teleseerr_uri,
            &[("Cookie", "monarr_session=expired-tok")],
            None,
        )
        .await;
        assert_eq!(s, StatusCode::UNAUTHORIZED);

        // Invalid values and unsupported/scope-broadening params return 400.
        for bad_query in [
            "sort=created",
            "sort=bogus",
            "sort=",
            "sortDirection=up",
            "sortDirection=descending",
            "sortDirection=",
            "mediaType=music",
            "mediaType=anime",
            "mediaType=",
            "filter=bogus",
            "filter=",
            "take=abc",
            "take=-1",
            "take=",
            "skip=abc",
            "skip=-1",
            "skip=",
            "sort_direction=desc",
            "media_type=movie",
            "requestedBy=2",
            "userId=1",
            "scope=all",
        ] {
            let (s, body) = list_compat_requests(&app, bad_query).await;
            assert_eq!(s, StatusCode::BAD_REQUEST, "{bad_query}: {body}");
            assert!(!body.to_string().contains("requestedBy"), "{bad_query}");
            assert!(!body.to_string().contains("userId"), "{bad_query}");
        }

        // Duplicate query parameters return 400.
        for dup_query in [
            "sort=added&sort=modified",
            "sort=added&sort=added",
            "sortDirection=asc&sortDirection=desc",
            "mediaType=movie&mediaType=tv",
            "filter=all&filter=pending",
            "take=10&take=20",
            "skip=0&skip=5",
        ] {
            let (s, body) = list_compat_requests(&app, dup_query).await;
            assert_eq!(s, StatusCode::BAD_REQUEST, "{dup_query}: {body}");
        }

        // Corrupt native timestamps fail closed with 500 and no partial results.
        let valid = approved_movie_record();
        for (field, bad_val) in [
            ("created_at", json!("not-a-timestamp")),
            ("updated_at", json!("not-a-timestamp")),
            ("updated_at", json!(12345)),
        ] {
            *ctrl.list_reply.lock().unwrap() =
                Some(json!([with_field_override(&valid, field, Some(bad_val))]));
            let (s, body) =
                list_compat_requests(&app, "take=20&skip=0&sort=modified&sortDirection=desc").await;
            assert_eq!(s, StatusCode::INTERNAL_SERVER_ERROR, "{field}: {body}");
            assert!(body.get("results").is_none(), "{field}: {body}");
        }
    }

    #[tokio::test]
    async fn p08e_seerr_compat_numeric_ids_opt_in_create_list_detail_count_and_decisions() {
        let ctrl = Arc::new(SeerrCompatTestControl::new());
        let native_tv = persisted_record(json!({
            "id": "6f0c2a55-0b8e-4f3e-9d2a-000000000101",
            "kind": "tv",
            "title": "Numeric Show",
            "tmdb_id": 95396,
            "user_id": "uid-req",
            "requested_by": "req",
            "status": "pending",
            "media_status": "pending",
            "season_numbers": [1, 2],
            "is_4k": false,
            "created_at": "2026-12-11T01:00:00Z",
            "updated_at": "2026-12-11T01:00:00Z"
        }));
        let native_movie = persisted_record(json!({
            "id": "6f0c2a55-0b8e-4f3e-9d2a-000000000102",
            "kind": "movie",
            "title": "Numeric Film",
            "tmdb_id": 550,
            "user_id": "uid-req",
            "requested_by": "req",
            "status": "pending",
            "media_status": "pending",
            "is_4k": true,
            "created_at": "2026-12-11T02:00:00Z",
            "updated_at": "2026-12-11T02:00:00Z"
        }));
        // Non-Seerr native record omitted from Seerr snapshot does not require numeric mapping.
        let native_music = persisted_record(json!({
            "id": "6f0c2a55-0b8e-4f3e-9d2a-000000000103",
            "kind": "music",
            "title": "Native Album",
            "external_id": "musicbrainz:5b11f4ce-a62d-471e-81fc-a69a8278c7da",
            "requested_by": "req",
            "status": "pending",
            "media_status": "pending",
            "created_at": "2026-12-11T03:00:00Z",
            "updated_at": "2026-12-11T03:00:00Z"
        }));
        *ctrl.list_reply.lock().unwrap() = Some(json!([
            native_tv.clone(),
            native_movie.clone(),
            native_music
        ]));
        *ctrl.user_rows_override.lock().unwrap() = Some(vec![native_movie.clone()]);

        let mut id_map = std::collections::HashMap::new();
        id_map.insert("6f0c2a55-0b8e-4f3e-9d2a-000000000101".to_string(), 101_u64);
        id_map.insert(
            "6f0c2a55-0b8e-4f3e-9d2a-000000000102".to_string(),
            MAX_SEERR_NUMERIC_ID,
        );
        *ctrl.numeric_ids_reply.lock().unwrap() = Ok(id_map);

        let live_cfg = Arc::new(tokio::sync::RwLock::new(WebConfig {
            auth_token: Some(SecretString::new("admin-tok")),
            seerr_compat_api_key: Some(SecretString::new("seerr-key-123")),
            seerr_compat_numeric_ids: false,
            ..Default::default()
        }));
        let app = crate::build_router_with_live_config(
            WebAppState {
                cfg: WebConfig {
                    auth_token: Some(SecretString::new("admin-tok")),
                    seerr_compat_api_key: Some(SecretString::new("seerr-key-123")),
                    seerr_compat_numeric_ids: false,
                    ..Default::default()
                },
                control: ctrl.clone(),
                mcp: None,
                events: EventBus::new(8),
            },
            None,
            live_cfg.clone(),
        );

        // Default false preserves native string UUIDs.
        let (s, default_list) = list_compat_requests(&app, "take=10&skip=0&filter=all").await;
        assert_eq!(s, StatusCode::OK, "{default_list}");
        assert_eq!(
            default_list["results"][0]["id"],
            "6f0c2a55-0b8e-4f3e-9d2a-000000000102"
        );

        // Opt-in via effective WebConfig enables numeric projection on all global paths.
        live_cfg.write().await.seerr_compat_numeric_ids = true;

        // 1. Create returns projected integer ID.
        *ctrl.create_reply.lock().unwrap() = Some(native_movie.clone());
        let (s, created) = post_compat_request(
            &app,
            json!({ "mediaType": "movie", "mediaId": 550, "is4k": true }),
        )
        .await;
        assert_eq!(s, StatusCode::CREATED, "{created}");
        assert_eq!(created["id"].as_u64(), Some(MAX_SEERR_NUMERIC_ID));

        // 2. List returns projected integer IDs with preserved pagination/order.
        let (s, list_body) =
            list_compat_requests(&app, "take=1&skip=0&sort=added&sortDirection=desc").await;
        assert_eq!(s, StatusCode::OK, "{list_body}");
        assert_eq!(list_body["pageInfo"]["results"], 2);
        assert_eq!(list_body["pageInfo"]["pages"], 2);
        assert_eq!(
            list_body["results"][0]["id"].as_u64(),
            Some(MAX_SEERR_NUMERIC_ID)
        );

        let (s, page2) =
            list_compat_requests(&app, "take=1&skip=1&sort=added&sortDirection=desc").await;
        assert_eq!(s, StatusCode::OK, "{page2}");
        assert_eq!(page2["results"][0]["id"].as_u64(), Some(101));

        // 3. Count returns accurate totals.
        let (s, count_body) = call_seerr(
            &app,
            "GET",
            "/seerr/api/v1/request/count",
            Some("seerr-key-123"),
            None,
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{count_body}");
        assert_eq!(count_body["total"], 2);
        assert_eq!(count_body["pending"], 2);

        // 4. Detail resolves by canonical numeric ID and returns integer ID.
        let (s, detail_body) = call_seerr(
            &app,
            "GET",
            &format!("/seerr/api/v1/request/{MAX_SEERR_NUMERIC_ID}"),
            Some("seerr-key-123"),
            None,
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{detail_body}");
        assert_eq!(detail_body["id"].as_u64(), Some(MAX_SEERR_NUMERIC_ID));

        // 5. Decisions resolve by numeric ID, pass unprojected native ID to ControlPlane,
        //    and return projected numeric ID.
        let admin_hdrs = [
            (header::AUTHORIZATION.as_str(), "Bearer admin-tok"),
            ("X-Api-Key", "seerr-key-123"),
        ];
        let (s, approved) = send_seerr_raw(
            &app,
            "POST",
            &format!("/seerr/api/v1/request/{MAX_SEERR_NUMERIC_ID}/approve"),
            &admin_hdrs,
            None,
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{approved}");
        assert_eq!(approved["id"].as_u64(), Some(MAX_SEERR_NUMERIC_ID));
        assert_eq!(approved["status"], 2);
        assert_eq!(
            ctrl.approved_calls.lock().unwrap().as_slice(),
            ["6f0c2a55-0b8e-4f3e-9d2a-000000000102"]
        );

        // Replay approve is idempotent with projected numeric ID and no duplicate mutation.
        let (s, replay) = send_seerr_raw(
            &app,
            "POST",
            &format!("/seerr/api/v1/request/{MAX_SEERR_NUMERIC_ID}/approve"),
            &admin_hdrs,
            Some("{}"),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{replay}");
        assert_eq!(replay, approved);
        assert_eq!(ctrl.approved_calls.lock().unwrap().len(), 1);

        // Decline second request by numeric ID 101.
        let (s, declined) = send_seerr_raw(
            &app,
            "POST",
            "/seerr/api/v1/request/101/decline",
            &admin_hdrs,
            None,
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{declined}");
        assert_eq!(declined["id"].as_u64(), Some(101));
        assert_eq!(declined["status"], 3);
        assert_eq!(
            ctrl.declined_calls.lock().unwrap().as_slice(),
            ["6f0c2a55-0b8e-4f3e-9d2a-000000000101"]
        );

        // Policy conflict readback on a pending request returns projected numeric ID when state
        // converged to target.
        let pending_race = persisted_record(json!({
            "id": "6f0c2a55-0b8e-4f3e-9d2a-000000000104",
            "kind": "movie",
            "title": "Race Film",
            "tmdb_id": 603,
            "requested_by": "req",
            "status": "pending",
            "media_status": "pending",
            "created_at": "2026-12-11T04:00:00Z",
            "updated_at": "2026-12-11T04:00:00Z"
        }));
        let approved_race = persisted_record(json!({
            "id": "6f0c2a55-0b8e-4f3e-9d2a-000000000104",
            "kind": "movie",
            "title": "Race Film",
            "tmdb_id": 603,
            "requested_by": "req",
            "status": "approved",
            "media_status": "processing",
            "created_at": "2026-12-11T04:00:00Z",
            "updated_at": "2026-12-11T04:05:00Z"
        }));
        *ctrl.list_reply.lock().unwrap() = Some(json!([pending_race]));
        if let Ok(ref mut m) = *ctrl.numeric_ids_reply.lock().unwrap() {
            m.insert("6f0c2a55-0b8e-4f3e-9d2a-000000000104".to_string(), 104_u64);
        }
        // Snapshot starts pending, then apply_decision would see Policy if already approved,
        // so simulate Policy error while readback has approved_race.
        *ctrl.decision_policy_error.lock().unwrap() = Some("already approved".to_string());
        *ctrl.list_reply.lock().unwrap() = Some(json!([approved_race]));
        let (s, race_resp) = send_seerr_raw(
            &app,
            "POST",
            "/seerr/api/v1/request/104/approve",
            &admin_hdrs,
            None,
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{race_resp}");
        assert_eq!(race_resp["id"].as_u64(), Some(104));
        assert_eq!(race_resp["status"], 2);

        // 6. Session routes still use native UUIDs even when numeric_ids is enabled, and
        //    sessions cannot mutate decisions.
        let (s, sess_list) = send_seerr_raw(
            &app,
            "GET",
            "/seerr/api/v1/request?take=10&skip=0&filter=all",
            &[("Cookie", "monarr_session=sess-req")],
            None,
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{sess_list}");
        assert_eq!(
            sess_list["results"][0]["id"],
            "6f0c2a55-0b8e-4f3e-9d2a-000000000102"
        );
        let (s, sess_detail) = send_seerr_raw(
            &app,
            "GET",
            "/seerr/api/v1/request/6f0c2a55-0b8e-4f3e-9d2a-000000000102",
            &[("Cookie", "monarr_session=sess-req")],
            None,
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{sess_detail}");
        assert_eq!(sess_detail["id"], "6f0c2a55-0b8e-4f3e-9d2a-000000000102");
        let (s, _) = send_seerr_raw(
            &app,
            "POST",
            "/seerr/api/v1/request/104/approve",
            &[("Cookie", "monarr_session=sess-admin")],
            None,
        )
        .await;
        assert_eq!(s, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn p08e_seerr_compat_numeric_ids_fail_closed_on_invalid_missing_colliding_and_native_fallback(
    ) {
        let ctrl = Arc::new(SeerrCompatTestControl::new());
        let req_a = persisted_record(json!({
            "id": "6f0c2a55-0b8e-4f3e-9d2a-000000000201",
            "kind": "movie",
            "title": "Film A",
            "tmdb_id": 550,
            "requested_by": "alice",
            "status": "pending",
            "media_status": "pending",
            "created_at": "2026-12-11T01:00:00Z",
            "updated_at": "2026-12-11T01:00:00Z"
        }));
        let req_b = persisted_record(json!({
            "id": "6f0c2a55-0b8e-4f3e-9d2a-000000000202",
            "kind": "tv",
            "title": "Show B",
            "tmdb_id": 95396,
            "requested_by": "bob",
            "status": "pending",
            "media_status": "pending",
            "season_numbers": [1],
            "created_at": "2026-12-11T02:00:00Z",
            "updated_at": "2026-12-11T02:00:00Z"
        }));
        *ctrl.list_reply.lock().unwrap() = Some(json!([req_a.clone(), req_b.clone()]));
        let mut valid_map = std::collections::HashMap::new();
        valid_map.insert("6f0c2a55-0b8e-4f3e-9d2a-000000000201".to_string(), 201_u64);
        valid_map.insert("6f0c2a55-0b8e-4f3e-9d2a-000000000202".to_string(), 202_u64);
        *ctrl.numeric_ids_reply.lock().unwrap() = Ok(valid_map.clone());

        let app = build_router(
            WebAppState {
                cfg: WebConfig {
                    auth_token: Some(SecretString::new("admin-tok")),
                    seerr_compat_api_key: Some(SecretString::new("seerr-key-123")),
                    seerr_compat_numeric_ids: true,
                    ..Default::default()
                },
                control: ctrl.clone(),
                mcp: None,
                events: EventBus::new(8),
            },
            None,
        );
        let admin_hdrs = [
            (header::AUTHORIZATION.as_str(), "Bearer admin-tok"),
            ("X-Api-Key", "seerr-key-123"),
        ];

        // 1. No fallback from numeric to native, and non-canonical / out-of-range IDs return 400.
        for bad_id in [
            "6f0c2a55-0b8e-4f3e-9d2a-000000000201",
            "0",
            "-1",
            "0201",
            "+201",
            "9007199254740992",
        ] {
            let (s, _) = call_seerr(
                &app,
                "GET",
                &format!("/seerr/api/v1/request/{bad_id}"),
                Some("seerr-key-123"),
                None,
            )
            .await;
            assert_eq!(s, StatusCode::BAD_REQUEST, "detail bad_id={bad_id}");
            let (s, _) = send_seerr_raw(
                &app,
                "POST",
                &format!("/seerr/api/v1/request/{bad_id}/approve"),
                &admin_hdrs,
                None,
            )
            .await;
            assert_eq!(s, StatusCode::BAD_REQUEST, "decide bad_id={bad_id}");
        }

        // Unknown canonical numeric ID returns 404.
        let (s, _) = call_seerr(
            &app,
            "GET",
            "/seerr/api/v1/request/99999",
            Some("seerr-key-123"),
            None,
        )
        .await;
        assert_eq!(s, StatusCode::NOT_FOUND);
        let (s, _) = send_seerr_raw(
            &app,
            "POST",
            "/seerr/api/v1/request/99999/approve",
            &admin_hdrs,
            None,
        )
        .await;
        assert_eq!(s, StatusCode::NOT_FOUND);

        // 2. Missing mapping, collision, out-of-range, invalid key, and ControlPlane error
        //    all fail closed with 500 across create, list, count, detail, and decide.
        let mut missing_map = valid_map.clone();
        missing_map.remove("6f0c2a55-0b8e-4f3e-9d2a-000000000202");

        let mut colliding_map = valid_map.clone();
        colliding_map.insert("6f0c2a55-0b8e-4f3e-9d2a-000000000202".to_string(), 201_u64);

        let mut zero_map = valid_map.clone();
        zero_map.insert("6f0c2a55-0b8e-4f3e-9d2a-000000000202".to_string(), 0);

        let mut unsafe_js_map = valid_map.clone();
        unsafe_js_map.insert(
            "6f0c2a55-0b8e-4f3e-9d2a-000000000202".to_string(),
            9_007_199_254_740_992,
        );

        let mut blank_key_map = valid_map.clone();
        blank_key_map.insert("  ".to_string(), 203);

        for (label, map_reply) in [
            ("missing mapping", Ok(missing_map)),
            ("colliding numeric ids", Ok(colliding_map)),
            ("zero numeric id", Ok(zero_map)),
            ("unsafe js integer", Ok(unsafe_js_map)),
            ("blank native key", Ok(blank_key_map)),
            ("control error", Err("db offline".to_string())),
        ] {
            *ctrl.numeric_ids_reply.lock().unwrap() = map_reply;

            for uri in [
                "/seerr/api/v1/request?take=10&filter=all",
                "/seerr/api/v1/request/count",
                "/seerr/api/v1/request/201",
            ] {
                let (s, body) = call_seerr(&app, "GET", uri, Some("seerr-key-123"), None).await;
                assert_eq!(
                    s,
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "{label} {uri}: {body}"
                );
            }

            let (s, body) = send_seerr_raw(
                &app,
                "POST",
                "/seerr/api/v1/request/201/approve",
                &admin_hdrs,
                None,
            )
            .await;
            assert_eq!(
                s,
                StatusCode::INTERNAL_SERVER_ERROR,
                "{label} decide: {body}"
            );

            *ctrl.create_reply.lock().unwrap() = Some(req_b.clone());
            let (s, body) = post_compat_request(
                &app,
                json!({ "mediaType": "tv", "mediaId": 95396, "seasons": [1] }),
            )
            .await;
            assert_eq!(
                s,
                StatusCode::INTERNAL_SERVER_ERROR,
                "{label} create: {body}"
            );
        }

        // 3. Decision reply native ID mismatch fails closed before projection.
        *ctrl.numeric_ids_reply.lock().unwrap() = Ok(valid_map);
        *ctrl.decision_reply_override.lock().unwrap() = Some(persisted_record(json!({
            "id": "6f0c2a55-0b8e-4f3e-9d2a-000000000202",
            "kind": "movie",
            "title": "Wrong Target",
            "tmdb_id": 550,
            "requested_by": "alice",
            "status": "approved",
            "media_status": "processing",
            "created_at": "2026-12-11T01:00:00Z",
            "updated_at": "2026-12-11T01:05:00Z"
        })));
        let (s, body) = send_seerr_raw(
            &app,
            "POST",
            "/seerr/api/v1/request/201/approve",
            &admin_hdrs,
            None,
        )
        .await;
        assert_eq!(s, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    }

    #[tokio::test]
    async fn p08_seerr_auth_me_returns_minimal_user_for_active_sessions_and_handles_missing_email()
    {
        let ctrl = Arc::new(SeerrCompatTestControl::new());
        {
            let mut sessions = ctrl.session_overrides.lock().unwrap();
            sessions.insert(
                "sess-alice".to_string(),
                json!({
                    "valid": true,
                    "user": {
                        "id": "uid-alice-native",
                        "username": "alice",
                        "email": "alice@example.com",
                        "role": "requester",
                        "is_admin": false,
                        "enabled": true,
                        "permissions": 32,
                        "password_hash": "$argon2id$secret",
                        "plex_token": "plex-secret",
                        "settings": { "region": "US" },
                        "created_at": "2026-12-01T10:00:00Z",
                        "updated_at": "2026-12-10T11:30:00Z"
                    }
                }),
            );
            sessions.insert(
                "sess-no-email".to_string(),
                json!({
                    "valid": true,
                    "user": {
                        "id": "uid-bob-native",
                        "username": "bob",
                        "email": null,
                        "role": "manager",
                        "enabled": true,
                        "createdAt": "2026-12-02T00:00:00Z",
                        "updatedAt": "2026-12-11T00:00:00Z"
                    }
                }),
            );
        }
        {
            let mut ids = ctrl.compat_user_ids.lock().unwrap();
            ids.insert("uid-alice-native".to_string(), Ok(7));
            ids.insert("uid-bob-native".to_string(), Ok(42));
        }

        let app = build_router(
            WebAppState {
                cfg: WebConfig {
                    auth_token: Some(SecretString::new("admin-tok")),
                    seerr_compat_api_key: Some(SecretString::new("seerr-key-123")),
                    enable_seerr_compat: true,
                    enable_requests_portal: true,
                    auth_bypass_local_lan: true,
                    ..Default::default()
                },
                control: ctrl.clone(),
                mcp: None,
                events: EventBus::new(8),
            },
            None,
        );

        // Non-admin requester session via cookie returns exact 5 allowlisted fields + Cache-Control.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/seerr/api/v1/auth/me")
                    .header(header::COOKIE, "monarr_session=sess-alice")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("private, no-store")
        );
        let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        let obj = body.as_object().expect("response must be JSON object");
        assert_eq!(obj.len(), 5, "unexpected extra fields: {body}");
        assert_eq!(obj["id"].as_u64(), Some(7));
        assert_eq!(obj["username"], "alice");
        assert_eq!(obj["email"], "alice@example.com");
        assert_eq!(obj["createdAt"], "2026-12-01T10:00:00Z");
        assert_eq!(obj["updatedAt"], "2026-12-10T11:30:00Z");

        // Non-admin manager session via Bearer session token with missing/null email returns "".
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/seerr/api/v1/auth/me")
                    .header(header::AUTHORIZATION, "Bearer sess-no-email")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        let obj = body.as_object().expect("response must be JSON object");
        assert_eq!(obj.len(), 5, "unexpected extra fields: {body}");
        assert_eq!(obj["id"].as_u64(), Some(42));
        assert_eq!(obj["username"], "bob");
        assert_eq!(obj["email"], "");
        assert_eq!(obj["createdAt"], "2026-12-02T00:00:00Z");
        assert_eq!(obj["updatedAt"], "2026-12-11T00:00:00Z");
    }

    #[tokio::test]
    async fn p08_seerr_auth_me_refuses_disabled_gates_non_session_mixed_query_and_invalid_identity()
    {
        let ctrl = Arc::new(SeerrCompatTestControl::new());
        {
            let mut sessions = ctrl.session_overrides.lock().unwrap();
            sessions.insert(
                "sess-alice".to_string(),
                json!({
                    "valid": true,
                    "user": {
                        "id": "uid-alice",
                        "username": "alice",
                        "email": "alice@example.com",
                        "role": "requester",
                        "enabled": true,
                        "created_at": "2026-12-01T10:00:00Z",
                        "updated_at": "2026-12-10T11:30:00Z"
                    }
                }),
            );
            sessions.insert(
                "sess-disabled".to_string(),
                json!({
                    "valid": true,
                    "user": {
                        "id": "uid-disabled",
                        "username": "disabled",
                        "role": "requester",
                        "enabled": false,
                        "created_at": "2026-12-01T10:00:00Z",
                        "updated_at": "2026-12-10T11:30:00Z"
                    }
                }),
            );
            sessions.insert(
                "sess-no-ts".to_string(),
                json!({
                    "valid": true,
                    "user": {
                        "id": "uid-no-ts",
                        "username": "nots",
                        "role": "requester",
                        "created_at": "2026-12-01T10:00:00Z"
                    }
                }),
            );
            sessions.insert(
                "sess-no-username".to_string(),
                json!({
                    "valid": true,
                    "user": {
                        "id": "uid-noname",
                        "username": "",
                        "role": "requester",
                        "created_at": "2026-12-01T10:00:00Z",
                        "updated_at": "2026-12-10T11:30:00Z"
                    }
                }),
            );
            sessions.insert(
                "sess-bad-alias".to_string(),
                json!({
                    "valid": true,
                    "user": {
                        "id": "uid-bad-alias",
                        "username": "badalias",
                        "role": "requester",
                        "created_at": "2026-12-01T10:00:00Z",
                        "updated_at": "2026-12-10T11:30:00Z"
                    }
                }),
            );
        }
        {
            let mut ids = ctrl.compat_user_ids.lock().unwrap();
            ids.insert("uid-alice".to_string(), Ok(1));
            ids.insert(
                "uid-disabled".to_string(),
                Err("user account is disabled".to_string()),
            );
            ids.insert("uid-no-ts".to_string(), Ok(2));
            ids.insert("uid-noname".to_string(), Ok(3));
            ids.insert("uid-bad-alias".to_string(), Ok(0));
        }

        let make_app = |enable_seerr_compat: bool, enable_requests_portal: bool| {
            build_router(
                WebAppState {
                    cfg: WebConfig {
                        auth_token: Some(SecretString::new("admin-tok")),
                        seerr_compat_api_key: Some(SecretString::new("seerr-key-123")),
                        enable_seerr_compat,
                        enable_requests_portal,
                        auth_bypass_local_lan: true,
                        ..Default::default()
                    },
                    control: ctrl.clone(),
                    mcp: None,
                    events: EventBus::new(8),
                },
                None,
            )
        };

        // Gates off: Seerr disabled -> 404, Portal disabled -> 403.
        let (s, _) = send_seerr_raw(
            &make_app(false, true),
            "GET",
            "/seerr/api/v1/auth/me",
            &[("Cookie", "monarr_session=sess-alice")],
            None,
        )
        .await;
        assert_eq!(s, StatusCode::NOT_FOUND);

        let (s, _) = send_seerr_raw(
            &make_app(true, false),
            "GET",
            "/seerr/api/v1/auth/me",
            &[("Cookie", "monarr_session=sess-alice")],
            None,
        )
        .await;
        assert_eq!(s, StatusCode::FORBIDDEN);

        let app = make_app(true, true);

        // API-key-only, admin-token-only, unauthenticated/LAN-bypass, and invalid session refused.
        for (hdrs, expected_note) in [
            (vec![("X-Api-Key", "seerr-key-123")], "seerr api key only"),
            (
                vec![(header::AUTHORIZATION.as_str(), "Bearer admin-tok")],
                "admin bearer token only",
            ),
            (vec![], "no credentials even with LAN bypass"),
            (
                vec![("Cookie", "monarr_session=invalid-sess")],
                "invalid session cookie",
            ),
        ] {
            let (s, _) = send_seerr_raw(&app, "GET", "/seerr/api/v1/auth/me", &hdrs, None).await;
            assert!(
                matches!(s, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN),
                "{expected_note}: got {s}"
            );
        }

        // Mixed credentials and query params refused.
        for (uri, hdrs, note) in [
            (
                "/seerr/api/v1/auth/me",
                vec![
                    ("Cookie", "monarr_session=sess-alice"),
                    ("X-Api-Key", "seerr-key-123"),
                ],
                "session + x-api-key",
            ),
            (
                "/seerr/api/v1/auth/me?apikey=seerr-key-123",
                vec![("Cookie", "monarr_session=sess-alice")],
                "session + query apikey",
            ),
            (
                "/seerr/api/v1/auth/me",
                vec![
                    ("Cookie", "monarr_session=sess-alice"),
                    (header::AUTHORIZATION.as_str(), "Bearer sess-alice"),
                ],
                "session cookie + bearer",
            ),
            (
                "/seerr/api/v1/auth/me",
                vec![
                    ("Cookie", "monarr_session=sess-alice"),
                    (header::AUTHORIZATION.as_str(), "Bearer admin-tok"),
                ],
                "session cookie + admin bearer",
            ),
            (
                "/seerr/api/v1/auth/me?userId=1",
                vec![("Cookie", "monarr_session=sess-alice")],
                "unexpected query param",
            ),
        ] {
            let (s, _) = send_seerr_raw(&app, "GET", uri, &hdrs, None).await;
            assert!(s.is_client_error(), "{note}: expected 4xx refusal, got {s}");
        }

        // Non-GET refused.
        let (s, _) = send_seerr_raw(
            &app,
            "POST",
            "/seerr/api/v1/auth/me",
            &[("Cookie", "monarr_session=sess-alice")],
            None,
        )
        .await;
        assert_eq!(s, StatusCode::FORBIDDEN);

        // Disabled user, missing timestamps, missing username, and malformed alias (0) refused.
        for (tok, note) in [
            ("sess-disabled", "disabled user"),
            ("sess-no-ts", "missing updatedAt"),
            ("sess-no-username", "empty username"),
            ("sess-bad-alias", "malformed alias 0"),
        ] {
            let (s, _) = send_seerr_raw(
                &app,
                "GET",
                "/seerr/api/v1/auth/me",
                &[("Cookie", &format!("monarr_session={tok}"))],
                None,
            )
            .await;
            assert!(
                s.is_client_error() || s == StatusCode::INTERNAL_SERVER_ERROR,
                "{note}: got {s}"
            );
        }
    }

    #[tokio::test]
    async fn p08e_seerr_v1_parity_status_settings_genres_regions_languages_and_delete() {
        let ctrl = Arc::new(SeerrCompatTestControl::new());
        let app = compat_app(ctrl.clone());
        let admin_hdrs = [
            (header::AUTHORIZATION.as_str(), "Bearer admin-tok"),
            ("X-Api-Key", "seerr-key-123"),
        ];

        let (s, appdata) = call_seerr(
            &app,
            "GET",
            "/seerr/api/v1/status/appdata",
            Some("seerr-key-123"),
            None,
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(appdata["appData"], json!(true));
        assert_eq!(appdata["appDataPath"], json!("[redacted]"));

        let (s, about) = call_seerr(
            &app,
            "GET",
            "/seerr/api/v1/settings/about",
            Some("seerr-key-123"),
            None,
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(about["totalRequests"], json!(2));
        assert_eq!(about["appDataPath"], json!("[redacted]"));

        let (s, regions) = call_seerr(
            &app,
            "GET",
            "/seerr/api/v1/regions",
            Some("seerr-key-123"),
            None,
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        assert!(regions.as_array().unwrap().len() >= 10);

        let (s, langs) = call_seerr(
            &app,
            "GET",
            "/seerr/api/v1/languages",
            Some("seerr-key-123"),
            None,
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        assert!(langs.as_array().unwrap().len() >= 10);

        let (s, g_tv) = call_seerr(
            &app,
            "GET",
            "/seerr/api/v1/genres/tv",
            Some("seerr-key-123"),
            None,
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(g_tv.as_array().unwrap()[0]["name"], "Action");

        // Request rootFolder path traversal fails closed with 400.
        let (s, _) = post_compat_request(
            &app,
            json!({
                "mediaType": "movie",
                "mediaId": 550,
                "rootFolder": "/media/../../etc/passwd"
            }),
        )
        .await;
        assert_eq!(s, StatusCode::BAD_REQUEST);

        // DELETE request requires admin Bearer token (API key alone is forbidden).
        let (s, _) = call_seerr(
            &app,
            "DELETE",
            "/seerr/api/v1/request/req-movie-1",
            Some("seerr-key-123"),
            None,
        )
        .await;
        assert_eq!(s, StatusCode::FORBIDDEN);

        let (s, _) = send_seerr_raw(
            &app,
            "DELETE",
            "/seerr/api/v1/request/req-movie-1",
            &admin_hdrs,
            None,
        )
        .await;
        assert_eq!(s, StatusCode::NO_CONTENT);
        assert_eq!(
            ctrl.deleted_calls.lock().unwrap().as_slice(),
            &["req-movie-1".to_string()]
        );
    }

    #[tokio::test]
    async fn p08e_seerr_v1_users_and_issues_enforce_admin_gate_and_redact_secrets() {
        let ctrl = Arc::new(SeerrCompatTestControl::new());
        *ctrl.user_rows_override.lock().unwrap() = Some(vec![persisted_record(json!({
            "id": "req-u-1",
            "kind": "movie",
            "title": "Alice Movie",
            "tmdb_id": 550,
            "user_id": "uid-alice",
            "requested_by": "alice",
            "status": "pending",
            "media_status": "pending",
            "created_at": "2026-12-10T00:00:00Z",
            "updated_at": "2026-12-10T00:00:00Z"
        }))]);
        let app = compat_app(ctrl.clone());
        let admin_hdrs = [
            (header::AUTHORIZATION.as_str(), "Bearer admin-tok"),
            ("X-Api-Key", "seerr-key-123"),
        ];

        // Non-admin API key is forbidden on /user endpoints.
        let (s, _) = call_seerr(
            &app,
            "GET",
            "/seerr/api/v1/user",
            Some("seerr-key-123"),
            None,
        )
        .await;
        assert_eq!(s, StatusCode::FORBIDDEN);

        // Admin Bearer token succeeds and strips password_hash / plex_token.
        let (s, users_page) =
            send_seerr_raw(&app, "GET", "/seerr/api/v1/user", &admin_hdrs, None).await;
        assert_eq!(s, StatusCode::OK);
        let serialized = users_page.to_string();
        assert!(!serialized.contains("password_hash"));
        assert!(!serialized.contains("supersecret"));
        assert!(!serialized.contains("plex-secret-token"));
        assert_eq!(users_page["pageInfo"]["results"], json!(1));
        assert_eq!(users_page["results"][0]["username"], json!("alice"));

        let (s, quota) = send_seerr_raw(
            &app,
            "GET",
            "/seerr/api/v1/user/uid-alice/quota",
            &admin_hdrs,
            None,
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(quota["movie"]["remaining"], json!(3));
        assert_eq!(quota["movie"]["restricted"], json!(false));
        assert_eq!(quota["tv"]["remaining"], json!(0));
        assert_eq!(quota["tv"]["restricted"], json!(true));

        let (s, u_reqs) = send_seerr_raw(
            &app,
            "GET",
            "/seerr/api/v1/user/uid-alice/requests",
            &admin_hdrs,
            None,
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(u_reqs["pageInfo"]["results"], json!(1));

        // Issue endpoints: count, list, create, detail, comment, resolve, and explicit 501 for open.
        let (s, counts) = call_seerr(
            &app,
            "GET",
            "/seerr/api/v1/issue/count",
            Some("seerr-key-123"),
            None,
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(counts["total"], json!(2));
        assert_eq!(counts["video"], json!(1));
        assert_eq!(counts["subtitles"], json!(1));
        assert_eq!(counts["open"], json!(1));
        assert_eq!(counts["closed"], json!(1));

        let (s, created_issue) = call_seerr(
            &app,
            "POST",
            "/seerr/api/v1/issue",
            Some("seerr-key-123"),
            Some(json!({ "issueType": 1, "mediaId": 550, "message": "corrupt stream" })),
        )
        .await;
        assert_eq!(s, StatusCode::CREATED);
        assert_eq!(created_issue["issueType"], json!(1));

        let (s, resolved) = send_seerr_raw(
            &app,
            "POST",
            "/seerr/api/v1/issue/iss-1/resolved",
            &admin_hdrs,
            None,
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(resolved["status"], json!(2));

        let (s, reopened) = send_seerr_raw(
            &app,
            "POST",
            "/seerr/api/v1/issue/iss-1/open",
            &admin_hdrs,
            None,
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{reopened}");
        assert_eq!(reopened["status"], json!(1));
    }

    #[tokio::test]
    async fn p08e_seerr_error_redaction_strips_db_paths_and_secrets() {
        let ctrl = Arc::new(SeerrCompatTestControl::new());
        *ctrl.list_error_override.lock().unwrap() = Some(MonarrError::Database(
            "sqlite error at /share/test-storage/monarr/monarr.db: SELECT * FROM users WHERE apikey=secret999"
                .into(),
        ));
        let app = compat_app(ctrl.clone());

        let (s, body) = call_seerr(
            &app,
            "GET",
            "/seerr/api/v1/request",
            Some("seerr-key-123"),
            None,
        )
        .await;
        assert_eq!(s, StatusCode::INTERNAL_SERVER_ERROR);
        let raw = body.to_string();
        assert!(!raw.contains("sqlite"));
        assert!(!raw.contains("test-storage"));
        assert!(!raw.contains("secret999"));
        assert_eq!(body["message"], json!("internal server error"));

        // Policy errors scrub bearer tokens, apikeys, and absolute paths while preserving message.
        let scrubbed = v1_routes::redact_seerr_error_text(
            "denied at /mnt/media/secret/file.mkv with Bearer topsecret123 and apikey=abc123",
        );
        assert!(!scrubbed.contains("topsecret123"));
        assert!(!scrubbed.contains("abc123"));
        assert!(!scrubbed.contains("/mnt/media/secret/file.mkv"));
        assert!(scrubbed.contains("[redacted]"));
        assert!(scrubbed.contains("[path-redacted]"));
    }

    #[tokio::test]
    async fn p08e_seerr_auth_local_and_logout_issue_and_clear_session_cookies() {
        let ctrl = Arc::new(SeerrCompatTestControl::new());
        let app = compat_app(ctrl.clone());

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/seerr/api/v1/auth/local")
                    .header("X-Api-Key", "seerr-key-123")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({ "email": "alice@example.test", "password": "ValidPass123!" })
                            .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let set_cookie = resp
            .headers()
            .get(header::SET_COOKIE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(set_cookie.contains("monarr_session=issued-sess-tok-123"));
        assert!(set_cookie.contains("HttpOnly"));
        assert_eq!(
            resp.headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("private, no-store")
        );
        let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["username"], json!("alice"));
        assert!(!body.to_string().contains("secret-must-not-leak"));

        // Logout revokes session token and clears cookie.
        let logout_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/seerr/api/v1/auth/logout")
                    .header("X-Api-Key", "seerr-key-123")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({ "token": "issued-sess-tok-123" }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(logout_resp.status(), StatusCode::OK);
        let clear_cookie = logout_resp
            .headers()
            .get(header::SET_COOKIE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(clear_cookie.contains("Max-Age=0"));
        assert_eq!(
            ctrl.logout_calls.lock().unwrap().as_slice(),
            &["issued-sess-tok-123".to_string()]
        );
    }

    fn session_principal(uid: &str, username: &str, permissions: u64) -> AuthPrincipal {
        AuthPrincipal {
            kind: "session".to_string(),
            user_id: Some(uid.to_string()),
            username: username.to_string(),
            role: "requester".to_string(),
            is_admin: false,
            movie_quota_limit: Some(5),
            tv_quota_limit: Some(3),
            raw_user: Some(json!({
                "id": uid,
                "username": username,
                "permissions": permissions,
            })),
        }
    }

    fn direct_seerr_app(
        ctrl: Arc<SeerrCompatTestControl>,
        principal: Option<AuthPrincipal>,
    ) -> axum::Router {
        let cfg = WebConfig {
            auth_token: Some(SecretString::new("admin-tok")),
            seerr_compat_api_key: Some(SecretString::new("seerr-key-123")),
            enable_seerr_compat: true,
            enable_requests_portal: true,
            ..Default::default()
        };
        let st = WebAppState {
            cfg: cfg.clone(),
            control: ctrl,
            mcp: None,
            events: EventBus::new(8),
        };
        router()
            .with_state(st)
            .layer(Extension(principal))
            .layer(Extension(EffectiveWebConfig(Arc::new(cfg))))
            .layer(Extension(Arc::new(crate::auth::AuthIpLimiter::new())))
    }

    #[tokio::test]
    async fn p08_wave1_request_put_and_retry_lifecycle_with_rbac_and_conflict_guards() {
        let ctrl = Arc::new(SeerrCompatTestControl::new());
        let pending_tv = persisted_record(json!({
            "id": "req-edit-tv",
            "kind": "tv",
            "title": "Severance",
            "tmdb_id": 95396,
            "user_id": "uid-alice",
            "requested_by": "alice",
            "status": "pending",
            "media_status": "pending",
            "season_numbers": [1],
            "is_4k": false,
            "created_at": "2026-12-10T01:00:00Z",
            "updated_at": "2026-12-10T01:00:00Z"
        }));
        let available_movie = persisted_record(json!({
            "id": "req-avail-1",
            "kind": "movie",
            "title": "Fight Club",
            "tmdb_id": 550,
            "user_id": "uid-alice",
            "requested_by": "alice",
            "status": "approved",
            "media_status": "available",
            "is_4k": false,
            "created_at": "2026-12-10T02:00:00Z",
            "updated_at": "2026-12-10T02:00:00Z"
        }));
        let failed_movie = persisted_record(json!({
            "id": "req-failed-1",
            "kind": "movie",
            "title": "Dune",
            "tmdb_id": 438631,
            "user_id": "uid-alice",
            "requested_by": "alice",
            "status": "failed",
            "media_status": "failed",
            "is_4k": false,
            "created_at": "2026-12-10T03:00:00Z",
            "updated_at": "2026-12-10T03:00:00Z"
        }));
        *ctrl.list_reply.lock().unwrap() = Some(json!([
            pending_tv.clone(),
            available_movie.clone(),
            failed_movie.clone()
        ]));
        ctrl.per_user_rows
            .lock()
            .unwrap()
            .insert("uid-alice".to_string(), vec![pending_tv, available_movie]);

        let alice_app = direct_seerr_app(
            ctrl.clone(),
            Some(session_principal("uid-alice", "alice", 1)),
        );
        let bob_app = direct_seerr_app(ctrl.clone(), Some(session_principal("uid-bob", "bob", 1)));
        let admin_app = direct_seerr_app(ctrl.clone(), Some(AuthPrincipal::admin_token()));
        let admin_hdrs = [(header::AUTHORIZATION.as_str(), "Bearer admin-tok")];

        // Non-owner Bob cannot edit Alice's pending request.
        let (s, _) = send_seerr_raw(
            &bob_app,
            "PUT",
            "/api/v1/request/req-edit-tv",
            &[],
            Some(&json!({ "seasons": [1, 2] }).to_string()),
        )
        .await;
        assert_eq!(s, StatusCode::FORBIDDEN);

        // Owner Alice cannot override rootFolder or escalate to 4K without 4K bit.
        let (s, _) = send_seerr_raw(
            &alice_app,
            "PUT",
            "/api/v1/request/req-edit-tv",
            &[],
            Some(&json!({ "rootFolder": "/media/tv" }).to_string()),
        )
        .await;
        assert_eq!(s, StatusCode::FORBIDDEN);

        let (s, _) = send_seerr_raw(
            &alice_app,
            "PUT",
            "/api/v1/request/req-edit-tv",
            &[],
            Some(&json!({ "is4k": true }).to_string()),
        )
        .await;
        assert_eq!(s, StatusCode::FORBIDDEN);

        // Owner Alice can include specials on her own pending TV request.
        let (s, edited_self) = send_seerr_raw(
            &alice_app,
            "PUT",
            "/api/v1/request/req-edit-tv",
            &[],
            Some(&json!({ "seasons": [2, 0, 0] }).to_string()),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{edited_self}");
        assert_eq!(
            edited_self["seasons"],
            json!([{ "seasonNumber": 0 }, { "seasonNumber": 2 }])
        );
        for invalid in [json!([0, -1]), json!([0.5]), json!([2147483648_i64])] {
            let (s, _) = send_seerr_raw(
                &alice_app,
                "PUT",
                "/api/v1/request/req-edit-tv",
                &[],
                Some(&json!({ "seasons": invalid }).to_string()),
            )
            .await;
            assert_eq!(s, StatusCode::BAD_REQUEST);
        }

        // Admin can edit profileId, rootFolder, serverId, tags, and is4k; path traversal rejected with 400.
        let (s, _) = send_seerr_raw(
            &admin_app,
            "PUT",
            "/api/v1/request/req-edit-tv",
            &admin_hdrs,
            Some(&json!({ "rootFolder": "/media/../../etc/passwd" }).to_string()),
        )
        .await;
        assert_eq!(s, StatusCode::BAD_REQUEST);

        let (s, edited_admin) = send_seerr_raw(
            &admin_app,
            "PUT",
            "/api/v1/request/req-edit-tv",
            &admin_hdrs,
            Some(
                &json!({
                    "profileId": 4,
                    "rootFolder": "/media/tv-4k",
                    "serverId": 2,
                    "tags": [10, 20],
                    "is4k": true
                })
                .to_string(),
            ),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{edited_admin}");
        // Partial PUT preserves earlier seasons edit.
        assert_eq!(
            edited_admin["seasons"],
            json!([{ "seasonNumber": 0 }, { "seasonNumber": 2 }])
        );
        assert_eq!(edited_admin["profileId"], json!(4));
        assert_eq!(edited_admin["rootFolder"], json!("/media/tv-4k"));
        assert_eq!(edited_admin["serverId"], json!(2));
        assert_eq!(edited_admin["tags"], json!([10, 20]));
        assert_eq!(edited_admin["is4k"], json!(true));

        // GET detail reflects stored overlay.
        let (s, detail) = send_seerr_raw(
            &admin_app,
            "GET",
            "/api/v1/request/req-edit-tv",
            &admin_hdrs,
            None,
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(detail["rootFolder"], json!("/media/tv-4k"));

        // Editing an already fulfilled (available) request fails closed with 409 Conflict.
        let (s, _) = send_seerr_raw(
            &admin_app,
            "PUT",
            "/api/v1/request/req-avail-1",
            &admin_hdrs,
            Some(&json!({ "profileId": 5 }).to_string()),
        )
        .await;
        assert_eq!(s, StatusCode::CONFLICT);

        // Retry requires admin/manager role (non-admin -> 403).
        let (s, _) = send_seerr_raw(
            &alice_app,
            "POST",
            "/api/v1/request/req-failed-1/retry",
            &[],
            None,
        )
        .await;
        assert_eq!(s, StatusCode::FORBIDDEN);

        // Retrying a non-failed (pending) request fails closed with 409 Conflict.
        let (s, _) = send_seerr_raw(
            &admin_app,
            "POST",
            "/api/v1/request/req-edit-tv/retry",
            &admin_hdrs,
            None,
        )
        .await;
        assert_eq!(s, StatusCode::CONFLICT);

        // Retrying a failed request transitions it to approved/processing (status=2, media.status=3).
        let (s, retried) = send_seerr_raw(
            &admin_app,
            "POST",
            "/api/v1/request/req-failed-1/retry",
            &admin_hdrs,
            None,
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{retried}");
        assert_eq!(retried["status"], json!(2));
        assert_eq!(retried["media"]["status"], json!(3));
    }

    #[tokio::test]
    async fn p08_wave1_issue_comment_crud_enforces_author_or_admin_ownership() {
        let ctrl = Arc::new(SeerrCompatTestControl::new());
        let alice_app = direct_seerr_app(
            ctrl.clone(),
            Some(session_principal("uid-alice", "alice", 1)),
        );
        let bob_app = direct_seerr_app(ctrl.clone(), Some(session_principal("uid-bob", "bob", 1)));
        let admin_app = direct_seerr_app(ctrl.clone(), Some(AuthPrincipal::admin_token()));
        let admin_hdrs = [(header::AUTHORIZATION.as_str(), "Bearer admin-tok")];

        // Alice posts a comment on iss-1.
        let (s, created) = send_seerr_raw(
            &alice_app,
            "POST",
            "/api/v1/issue/iss-1/comment",
            &[],
            Some(&json!({ "message": "Audio drops at 14:20" }).to_string()),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{created}");
        let cid = created["id"].as_str().unwrap().to_string();

        // Alice (author) can GET and PUT her own comment.
        let (s, got) = send_seerr_raw(
            &alice_app,
            "GET",
            &format!("/api/v1/issueComment/{cid}"),
            &[],
            None,
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{got}");
        assert_eq!(got["message"], json!("Audio drops at 14:20"));

        let (s, updated) = send_seerr_raw(
            &alice_app,
            "PUT",
            &format!("/api/v1/issueComment/{cid}"),
            &[],
            Some(&json!({ "message": "Audio drops at 14:25" }).to_string()),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{updated}");
        assert_eq!(updated["message"], json!("Audio drops at 14:25"));

        // Bob (non-author, non-admin) is strictly forbidden on GET, PUT, and DELETE.
        for (method, body) in [
            ("GET", None),
            ("PUT", Some(json!({ "message": "hijack" }).to_string())),
            ("DELETE", None),
        ] {
            let (s, _) = send_seerr_raw(
                &bob_app,
                method,
                &format!("/api/v1/issueComment/{cid}"),
                &[],
                body.as_deref(),
            )
            .await;
            assert_eq!(s, StatusCode::FORBIDDEN, "Bob {method} must be 403");
        }

        // Admin can GET, PUT, and DELETE Alice's comment.
        let (s, admin_edit) = send_seerr_raw(
            &admin_app,
            "PUT",
            &format!("/api/v1/issueComment/{cid}"),
            &admin_hdrs,
            Some(&json!({ "message": "Moderation note" }).to_string()),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{admin_edit}");
        assert_eq!(admin_edit["message"], json!("Moderation note"));

        let (s, _) = send_seerr_raw(
            &admin_app,
            "DELETE",
            &format!("/api/v1/issueComment/{cid}"),
            &admin_hdrs,
            None,
        )
        .await;
        assert_eq!(s, StatusCode::NO_CONTENT);

        let (s, _) = send_seerr_raw(
            &admin_app,
            "GET",
            &format!("/api/v1/issueComment/{cid}"),
            &admin_hdrs,
            None,
        )
        .await;
        assert_eq!(s, StatusCode::NOT_FOUND);

        // Non-admin cannot DELETE issue; admin DELETE hides issue from detail and count.
        let (s, _) = send_seerr_raw(&bob_app, "DELETE", "/api/v1/issue/iss-1", &[], None).await;
        assert_eq!(s, StatusCode::FORBIDDEN);

        let (s, _) = send_seerr_raw(
            &admin_app,
            "DELETE",
            "/api/v1/issue/iss-1",
            &admin_hdrs,
            None,
        )
        .await;
        assert_eq!(s, StatusCode::NO_CONTENT);

        let (s, _) =
            send_seerr_raw(&admin_app, "GET", "/api/v1/issue/iss-1", &admin_hdrs, None).await;
        assert_eq!(s, StatusCode::NOT_FOUND);

        let (s, counts) =
            send_seerr_raw(&admin_app, "GET", "/api/v1/issue/count", &admin_hdrs, None).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(counts["total"], json!(1));
    }

    #[tokio::test]
    async fn p08_wave1_auth_plex_and_zero_oracle_password_reset_single_use_and_expiry() {
        let ctrl = Arc::new(SeerrCompatTestControl::new());
        let app = direct_seerr_app(ctrl.clone(), None);

        // POST /api/v1/auth/plex rejects invalid token without echoing it.
        let bad_tok = "plex-secret-invalid-999";
        let (s, err_body) = send_seerr_raw(
            &app,
            "POST",
            "/api/v1/auth/plex",
            &[],
            Some(&json!({ "authToken": bad_tok }).to_string()),
        )
        .await;
        assert_eq!(s, StatusCode::UNAUTHORIZED);
        assert!(!err_body.to_string().contains(bad_tok));

        // POST /api/v1/auth/plex accepts verified session token and sets HttpOnly cookie + no-store.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/auth/plex")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(json!({ "authToken": "sess-req" }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let set_cookie = resp
            .headers()
            .get(header::SET_COOKIE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(set_cookie.contains("monarr_session=sess-req"));
        assert!(set_cookie.contains("HttpOnly"));
        assert_eq!(
            resp.headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("private, no-store")
        );

        // Zero-oracle password reset: identical 200 {"status":"ok"} for existing & unknown emails.
        let (s_missing, body_missing) = send_seerr_raw(
            &app,
            "POST",
            "/api/v1/auth/reset-password",
            &[],
            Some(&json!({ "email": "nobody@example.test" }).to_string()),
        )
        .await;
        assert_eq!(s_missing, StatusCode::OK);
        assert_eq!(ctrl.reset_tokens_db.lock().unwrap().len(), 0);

        let (s_exists, body_exists) = send_seerr_raw(
            &app,
            "POST",
            "/api/v1/auth/reset-password",
            &[],
            Some(&json!({ "email": "alice@example.test" }).to_string()),
        )
        .await;
        assert_eq!(s_exists, StatusCode::OK);
        assert_eq!(body_missing, body_exists);
        assert_eq!(body_exists, json!({ "status": "ok" }));
        assert_eq!(ctrl.reset_tokens_db.lock().unwrap().len(), 1);

        // Expired token fails closed with 400.
        let expired_guid = "expired-reset-guid-1";
        ctrl.reset_tokens_db.lock().unwrap().insert(
            expired_guid.to_string(),
            (
                "uid-alice".to_string(),
                chrono::Utc::now().timestamp() - 60,
                false,
            ),
        );
        let (s, _) = send_seerr_raw(
            &app,
            "POST",
            &format!("/api/v1/auth/reset-password/{expired_guid}"),
            &[],
            Some(&json!({ "password": "NewStrongPass!2026" }).to_string()),
        )
        .await;
        assert_eq!(s, StatusCode::BAD_REQUEST);

        // Valid single-use token succeeds once, updates user password, and fails on replay.
        let valid_guid = "valid-reset-guid-2";
        ctrl.reset_tokens_db.lock().unwrap().insert(
            valid_guid.to_string(),
            (
                "uid-alice".to_string(),
                chrono::Utc::now().timestamp() + 300,
                false,
            ),
        );

        // Weak password (< 8 chars) rejected without consuming token.
        let (s, _) = send_seerr_raw(
            &app,
            "POST",
            &format!("/api/v1/auth/reset-password/{valid_guid}"),
            &[],
            Some(&json!({ "password": "short" }).to_string()),
        )
        .await;
        assert_eq!(s, StatusCode::BAD_REQUEST);

        let (s, confirm_ok) = send_seerr_raw(
            &app,
            "POST",
            &format!("/api/v1/auth/reset-password/{valid_guid}"),
            &[],
            Some(&json!({ "password": "NewStrongPass!2026" }).to_string()),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{confirm_ok}");
        assert_eq!(confirm_ok, json!({ "status": "ok" }));
        {
            let updates = ctrl.updated_users.lock().unwrap();
            assert_eq!(updates.len(), 1);
            assert_eq!(updates[0].0, "uid-alice");
            assert_eq!(updates[0].1["password"], json!("NewStrongPass!2026"));
        }

        // Single-use replay rejected.
        let (s, _) = send_seerr_raw(
            &app,
            "POST",
            &format!("/api/v1/auth/reset-password/{valid_guid}"),
            &[],
            Some(&json!({ "password": "AnotherStrongPass!2026" }).to_string()),
        )
        .await;
        assert_eq!(s, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn p08_wave1_user_rbac_settings_deny_cross_user_and_parameter_tampering() {
        let ctrl = Arc::new(SeerrCompatTestControl::new());
        *ctrl.users_override.lock().unwrap() = Some(vec![
            json!({
                "id": "uid-alice",
                "username": "alice",
                "display_name": "Alice",
                "email": "alice@example.test",
                "permissions": 3,
                "movie_quota_limit": 5,
                "movie_quota_days": 7,
                "tv_quota_limit": 3,
                "tv_quota_days": 7,
                "created_at": "2026-12-10T00:00:00Z",
                "updated_at": "2026-12-10T00:00:00Z"
            }),
            json!({
                "id": "uid-bob",
                "username": "bob",
                "display_name": "Bob",
                "email": "bob@example.test",
                "permissions": 1,
                "movie_quota_limit": 2,
                "movie_quota_days": 7,
                "tv_quota_limit": 2,
                "tv_quota_days": 7,
                "created_at": "2026-12-10T00:00:00Z",
                "updated_at": "2026-12-10T00:00:00Z"
            }),
        ]);
        let alice_app = direct_seerr_app(
            ctrl.clone(),
            Some(session_principal("uid-alice", "alice", 3)),
        );
        let manager_app = direct_seerr_app(
            ctrl.clone(),
            Some(session_principal("uid-mgr", "mgr", (1 << 6) | 19)),
        );

        // Alice can read & update her own safe settings, password, notifications, quota, requests, watchlist.
        let (s, main_get) = send_seerr_raw(
            &alice_app,
            "GET",
            "/api/v1/user/uid-alice/settings/main",
            &[],
            None,
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{main_get}");
        assert_eq!(main_get["username"], json!("alice"));

        let (s, _) = send_seerr_raw(
            &alice_app,
            "POST",
            "/api/v1/user/uid-alice/settings/main",
            &[],
            Some(&json!({ "locale": "en-US", "region": "US" }).to_string()),
        )
        .await;
        assert_eq!(s, StatusCode::OK);

        let (s, _) = send_seerr_raw(
            &alice_app,
            "POST",
            "/api/v1/user/uid-alice/settings/notifications",
            &[],
            Some(&json!({ "emailEnabled": false, "discordEnabled": true }).to_string()),
        )
        .await;
        assert_eq!(s, StatusCode::OK);

        let (s, _) = send_seerr_raw(
            &alice_app,
            "POST",
            "/api/v1/user/uid-alice/settings/password",
            &[],
            Some(&json!({ "newPassword": "AliceNewPass!2026" }).to_string()),
        )
        .await;
        assert_eq!(
            s,
            StatusCode::BAD_REQUEST,
            "missing currentPassword must fail"
        );

        let (s, _) = send_seerr_raw(
            &alice_app,
            "POST",
            "/api/v1/user/uid-alice/settings/password",
            &[],
            Some(
                &json!({
                    "currentPassword": "WrongPass!2026",
                    "newPassword": "AliceNewPass!2026"
                })
                .to_string(),
            ),
        )
        .await;
        assert_eq!(s, StatusCode::FORBIDDEN, "wrong currentPassword must fail");

        let (s, _) = send_seerr_raw(
            &alice_app,
            "POST",
            "/api/v1/user/uid-alice/settings/password",
            &[],
            Some(
                &json!({
                    "currentPassword": "ValidPass123!",
                    "newPassword": "AliceNewPass!2026"
                })
                .to_string(),
            ),
        )
        .await;
        assert_eq!(s, StatusCode::NO_CONTENT);

        for own_uri in [
            "/api/v1/user/uid-alice/quota",
            "/api/v1/user/uid-alice/requests",
            "/api/v1/user/uid-alice/watchlist",
            "/api/v1/user/uid-alice/settings/permissions",
            "/api/v1/user/uid-alice/settings/password",
        ] {
            let (s, _) = send_seerr_raw(&alice_app, "GET", own_uri, &[], None).await;
            assert_eq!(s, StatusCode::OK, "{own_uri}");
        }

        // Alice CANNOT read or write Bob's settings, quota, requests, or watchlist -> 403.
        for (method, uri, body) in [
            ("GET", "/api/v1/user/uid-bob/settings/main", None),
            (
                "POST",
                "/api/v1/user/uid-bob/settings/main",
                Some(json!({"locale":"fr"}).to_string()),
            ),
            ("GET", "/api/v1/user/uid-bob/settings/permissions", None),
            (
                "POST",
                "/api/v1/user/uid-bob/settings/password",
                Some(json!({"newPassword":"HijackPass123!"}).to_string()),
            ),
            ("GET", "/api/v1/user/uid-bob/settings/notifications", None),
            ("GET", "/api/v1/user/uid-bob/quota", None),
            ("GET", "/api/v1/user/uid-bob/requests", None),
            ("GET", "/api/v1/user/uid-bob/watchlist", None),
        ] {
            let (s, _) = send_seerr_raw(&alice_app, method, uri, &[], body.as_deref()).await;
            assert_eq!(
                s,
                StatusCode::FORBIDDEN,
                "cross-user {method} {uri} must be 403"
            );
        }

        // Alice CANNOT elevate her own permissions or tamper with privileged fields -> 403.
        let (s, _) = send_seerr_raw(
            &alice_app,
            "POST",
            "/api/v1/user/uid-alice/settings/permissions",
            &[],
            Some(&json!({ "permissions": 255 }).to_string()),
        )
        .await;
        assert_eq!(s, StatusCode::FORBIDDEN);

        for tampered in [
            json!({ "permissions": 255 }),
            json!({ "role": "admin" }),
            json!({ "movieQuotaLimit": 999 }),
        ] {
            let (s, _) = send_seerr_raw(
                &alice_app,
                "POST",
                "/api/v1/user/uid-alice/settings/main",
                &[],
                Some(&tampered.to_string()),
            )
            .await;
            assert_eq!(s, StatusCode::FORBIDDEN, "tamper {tampered} must be 403");
        }

        let (s, _) = send_seerr_raw(
            &alice_app,
            "POST",
            "/api/v1/user/uid-alice/settings/notifications",
            &[],
            Some(&json!({ "emailEnabled": true, "isAdmin": true }).to_string()),
        )
        .await;
        assert_eq!(s, StatusCode::FORBIDDEN);

        // Account with MANAGE_USERS bit (1<<6) CAN update Bob's permissions and quotas, as
        // long as it holds what it hands out (19 = request, 4K request, manage issues).
        let (s, perm_res) = send_seerr_raw(
            &manager_app,
            "POST",
            "/api/v1/user/uid-bob/settings/permissions",
            &[],
            Some(&json!({ "permissions": 19 }).to_string()),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{perm_res}");
        assert_eq!(perm_res["permissions"], json!(19));
    }

    #[tokio::test]
    async fn manage_users_holder_cannot_take_over_an_admin_or_grant_unheld_permissions() {
        let ctrl = Arc::new(SeerrCompatTestControl::new());
        let user = |id: &str, role: &str, permissions: u64| {
            json!({
                "id": id, "username": id, "email": format!("{id}@example.test"),
                "role": role, "permissions": permissions,
                "created_at": "2026-12-10T00:00:00Z", "updated_at": "2026-12-10T00:00:00Z"
            })
        };
        *ctrl.users_override.lock().unwrap() = Some(vec![
            user("uid-boss", "admin", 0x1ff),
            user("uid-bitadmin", "requester", 1 << 7),
            user("uid-bob", "requester", 1),
            user("uid-mgr", "requester", (1 << 6) | 1),
        ]);
        let manager = direct_seerr_app(
            ctrl.clone(),
            Some(session_principal("uid-mgr", "mgr", (1 << 6) | 1)),
        );
        let link = json!({ "authToken": "attacker-plex-token", "serverId": "plex-main" });

        for target in ["uid-boss", "uid-bitadmin"] {
            for (method, path, body) in [
                (
                    "POST",
                    "settings/main",
                    json!({ "email": "evil@example.test" }),
                ),
                (
                    "POST",
                    "settings/password",
                    json!({ "newPassword": "HijackPass!2026" }),
                ),
                ("POST", "settings/permissions", json!({ "permissions": 1 })),
                (
                    "POST",
                    "settings/notifications",
                    json!({ "emailEnabled": false }),
                ),
                ("POST", "settings/linked-accounts/plex", link.clone()),
                ("DELETE", "settings/linked-accounts/plex", json!({})),
            ] {
                let uri = format!("/api/v1/user/{target}/{path}");
                let (s, b) =
                    send_seerr_raw(&manager, method, &uri, &[], Some(&body.to_string())).await;
                assert_eq!(s, StatusCode::FORBIDDEN, "{method} {uri}: {b}");
            }
            let uri = format!("/api/v1/user/{target}");
            let body = json!({ "password": "HijackPass!2026" }).to_string();
            let (s, _) = send_seerr_raw(&manager, "PUT", &uri, &[], Some(&body)).await;
            assert_eq!(s, StatusCode::FORBIDDEN);
            let (s, _) = send_seerr_raw(&manager, "DELETE", &uri, &[], None).await;
            assert_eq!(s, StatusCode::FORBIDDEN);
        }

        // A non-admin's login identity is not the manager's to attach either.
        let (s, _) = send_seerr_raw(
            &manager,
            "POST",
            "/api/v1/user/uid-bob/settings/linked-accounts/plex",
            &[],
            Some(&link.to_string()),
        )
        .await;
        assert_eq!(s, StatusCode::FORBIDDEN);

        // Admin, permissions the manager lacks, and roles that imply them are refused.
        for (method, path, body) in [
            (
                "POST",
                "/settings/permissions",
                json!({ "permissions": 128 }),
            ),
            (
                "POST",
                "/settings/permissions",
                json!({ "permissions": 33 }),
            ),
            ("POST", "/settings/main", json!({ "autoApprove4k": true })),
            ("PUT", "", json!({ "role": "admin" })),
            ("PUT", "", json!({ "role": "manager" })),
            ("PUT", "", json!({ "permissions": 511 })),
        ] {
            for target in ["uid-bob", "uid-mgr"] {
                let uri = format!("/api/v1/user/{target}{path}");
                let (s, b) =
                    send_seerr_raw(&manager, method, &uri, &[], Some(&body.to_string())).await;
                assert_eq!(s, StatusCode::FORBIDDEN, "{method} {uri} {body}: {b}");
            }
        }
        assert!(ctrl.settings_updates.lock().unwrap().is_empty());
        assert!(ctrl.updated_users.lock().unwrap().is_empty());
        assert!(ctrl.linked_accounts_db.lock().unwrap().is_empty());

        // Ordinary user management still works, including a reset without Bob's password.
        for (path, body) in [
            ("settings/permissions", json!({ "permissions": 65 })),
            ("settings/main", json!({ "movieQuotaLimit": 4 })),
            (
                "settings/password",
                json!({ "newPassword": "BobResetPass!2026" }),
            ),
        ] {
            let uri = format!("/api/v1/user/uid-bob/{path}");
            let (s, b) = send_seerr_raw(&manager, "POST", &uri, &[], Some(&body.to_string())).await;
            assert!(s.is_success(), "{uri}: {s} {b}");
        }
    }

    #[tokio::test]
    async fn admin_session_changes_own_password_only_with_the_current_one() {
        let ctrl = Arc::new(SeerrCompatTestControl::new());
        let mut boss = session_principal("uid-alice", "alice", 0x1ff);
        boss.role = "admin".to_string();
        boss.is_admin = true;
        let app = direct_seerr_app(ctrl.clone(), Some(boss));
        let own = "/api/v1/user/uid-alice/settings/password";

        let body = json!({ "newPassword": "BossNewPass!2026" }).to_string();
        let (s, _) = send_seerr_raw(&app, "POST", own, &[], Some(&body)).await;
        assert_eq!(s, StatusCode::BAD_REQUEST);
        let body = json!({ "password": "BossNewPass!2026" }).to_string();
        let (s, _) = send_seerr_raw(&app, "PUT", "/api/v1/user/uid-alice", &[], Some(&body)).await;
        assert_eq!(s, StatusCode::FORBIDDEN);
        assert!(ctrl.updated_users.lock().unwrap().is_empty());

        let body = json!({
            "currentPassword": "ValidPass123!",
            "newPassword": "BossNewPass!2026",
            "__actor_is_admin": false,
        })
        .to_string();
        let (s, _) = send_seerr_raw(&app, "POST", own, &[], Some(&body)).await;
        assert_eq!(s, StatusCode::NO_CONTENT);
        assert_eq!(
            ctrl.settings_updates.lock().unwrap().as_slice(),
            &[(
                "uid-alice".to_string(),
                "password".to_string(),
                false,
                false
            )]
        );
    }

    #[tokio::test]
    async fn p08_wave1_watchlist_media_override_rule_blocklist_and_discovery_filters() {
        let ctrl = Arc::new(SeerrCompatTestControl::new());
        let now = chrono::Utc::now();
        ctrl.library_items
            .lock()
            .unwrap()
            .push(monarr_core::CatalogItem {
                id: "media-550".to_string(),
                kind: MediaKind::Movie,
                title: "Fight Club".to_string(),
                year: Some(1999),
                external_id: Some("tmdb:550".to_string()),
                monitored: true,
                quality_profile: "HD-1080p".to_string(),
                root_path: std::path::PathBuf::from("/media/movies"),
                status: "processing".to_string(),
                metadata_json: json!({}),
                created_at: now,
                updated_at: now,
            });
        let alice_app = direct_seerr_app(
            ctrl.clone(),
            Some(session_principal("uid-alice", "alice", 1)),
        );
        let bob_app = direct_seerr_app(ctrl.clone(), Some(session_principal("uid-bob", "bob", 1)));
        let admin_app = direct_seerr_app(ctrl.clone(), Some(AuthPrincipal::admin_token()));
        let admin_hdrs = [(header::AUTHORIZATION.as_str(), "Bearer admin-tok")];

        // Watchlist CRUD + per-user isolation + /discover/watchlist.
        let (s, wl_add) = send_seerr_raw(
            &alice_app,
            "POST",
            "/api/v1/watchlist",
            &[],
            Some(
                &json!({ "tmdbId": 550, "mediaType": "movie", "title": "Fight Club" }).to_string(),
            ),
        )
        .await;
        assert_eq!(s, StatusCode::CREATED, "{wl_add}");
        assert_eq!(wl_add["tmdbId"], json!(550));

        let (s, alice_wl) =
            send_seerr_raw(&alice_app, "GET", "/api/v1/discover/watchlist", &[], None).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(alice_wl["totalResults"], json!(0));

        // Discover filters shared queue entries, the owner's saved list remains unchanged.
        let (s, alice_wl) = send_seerr_raw(&alice_app, "GET", "/api/v1/watchlist", &[], None).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(alice_wl["totalResults"], json!(1));

        let (s, bob_wl) = send_seerr_raw(&bob_app, "GET", "/api/v1/watchlist", &[], None).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(bob_wl["totalResults"], json!(0));

        let (s, _) = send_seerr_raw(&alice_app, "DELETE", "/api/v1/watchlist/550", &[], None).await;
        assert_eq!(s, StatusCode::NO_CONTENT);

        // overrideRule CRUD: non-admin 403, path traversal 400, admin CRUD works.
        let (s, _) = send_seerr_raw(&alice_app, "GET", "/api/v1/overrideRule", &[], None).await;
        assert_eq!(s, StatusCode::FORBIDDEN);

        let (s, _) = send_seerr_raw(
            &admin_app,
            "POST",
            "/api/v1/overrideRule",
            &admin_hdrs,
            Some(&json!({ "rootFolder": "/media/../secret" }).to_string()),
        )
        .await;
        assert_eq!(s, StatusCode::BAD_REQUEST);

        let (s, created_rule) = send_seerr_raw(
            &admin_app,
            "POST",
            "/api/v1/overrideRule",
            &admin_hdrs,
            Some(
                &json!({
                    "genre": "28",
                    "profileId": 3,
                    "rootFolder": "/media/action",
                    "tags": [7]
                })
                .to_string(),
            ),
        )
        .await;
        assert_eq!(s, StatusCode::CREATED, "{created_rule}");
        let rule_id = created_rule["id"].as_u64().unwrap();

        let (s, updated_rule) = send_seerr_raw(
            &admin_app,
            "PUT",
            &format!("/api/v1/overrideRule/{rule_id}"),
            &admin_hdrs,
            Some(&json!({ "profileId": 9, "rootFolder": "/media/action-4k" }).to_string()),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{updated_rule}");
        assert_eq!(updated_rule["profileId"], json!(9));

        let (s, rules_list) =
            send_seerr_raw(&admin_app, "GET", "/api/v1/overrideRule", &admin_hdrs, None).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(rules_list.as_array().unwrap().len(), 1);

        let (s, _) = send_seerr_raw(
            &admin_app,
            "DELETE",
            &format!("/api/v1/overrideRule/{rule_id}"),
            &admin_hdrs,
            None,
        )
        .await;
        assert_eq!(s, StatusCode::NO_CONTENT);

        // blocklist CRUD: non-admin 403, admin add forwards movie_exclusion_add, list, delete.
        let (s, _) = send_seerr_raw(&alice_app, "GET", "/api/v1/blocklist", &[], None).await;
        assert_eq!(s, StatusCode::FORBIDDEN);

        let (s, blk_add) = send_seerr_raw(
            &admin_app,
            "POST",
            "/api/v1/blocklist",
            &admin_hdrs,
            Some(
                &json!({ "tmdbId": 550, "mediaType": "movie", "title": "Fight Club" }).to_string(),
            ),
        )
        .await;
        assert_eq!(s, StatusCode::CREATED, "{blk_add}");
        assert_eq!(ctrl.exclusions_added.lock().unwrap().len(), 1);

        let (s, blk_list) =
            send_seerr_raw(&admin_app, "GET", "/api/v1/blocklist", &admin_hdrs, None).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(blk_list["pageInfo"]["results"], json!(1));

        let (s, _) = send_seerr_raw(
            &admin_app,
            "DELETE",
            "/api/v1/blocklist/550",
            &admin_hdrs,
            None,
        )
        .await;
        assert_eq!(s, StatusCode::NO_CONTENT);

        // media GET / status update / DELETE + non-admin 403.
        let (s, media_list) =
            send_seerr_raw(&admin_app, "GET", "/api/v1/media", &admin_hdrs, None).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(media_list["pageInfo"]["results"], json!(1));
        assert_eq!(media_list["results"][0]["status"], json!(3));

        let (s, _) = send_seerr_raw(
            &alice_app,
            "POST",
            "/api/v1/media/media-550/available",
            &[],
            None,
        )
        .await;
        assert_eq!(s, StatusCode::FORBIDDEN);

        let (s, media_upd) = send_seerr_raw(
            &admin_app,
            "POST",
            "/api/v1/media/media-550/available",
            &admin_hdrs,
            None,
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{media_upd}");
        assert_eq!(media_upd["status"], json!(5));

        let (s, _) = send_seerr_raw(
            &admin_app,
            "DELETE",
            "/api/v1/media/media-550",
            &admin_hdrs,
            None,
        )
        .await;
        assert_eq!(s, StatusCode::NO_CONTENT);

        let (s, media_after) =
            send_seerr_raw(&admin_app, "GET", "/api/v1/media", &admin_hdrs, None).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(media_after["pageInfo"]["results"], json!(0));

        // Discovery extensions: genreslider, keyword, studio, network + invalid id 400.
        for (uri, expect_array) in [
            ("/api/v1/discover/genreslider/movie", true),
            ("/api/v1/discover/genreslider/tv", true),
            ("/api/v1/discover/keyword/42", false),
            ("/api/v1/discover/keyword/42/movies", false),
            ("/api/v1/discover/studio/7", false),
            ("/api/v1/discover/movies/studio/7", false),
            ("/api/v1/discover/network/213", false),
            ("/api/v1/discover/tv/network/213", false),
        ] {
            let (s, body) = send_seerr_raw(&admin_app, "GET", uri, &admin_hdrs, None).await;
            assert_eq!(s, StatusCode::OK, "{uri}: {body}");
            if expect_array {
                assert!(body.is_array(), "{uri}: {body}");
            } else {
                assert!(body["results"].is_array(), "{uri}: {body}");
            }
        }
        let (s, _) = send_seerr_raw(
            &admin_app,
            "GET",
            "/api/v1/discover/keyword/0",
            &admin_hdrs,
            None,
        )
        .await;
        assert_eq!(s, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn p08_track4b1_native_requests_extensions_work_with_seerr_compat_disabled() {
        let ctrl = Arc::new(SeerrCompatTestControl::new());
        let now = chrono::Utc::now();
        ctrl.library_items
            .lock()
            .unwrap()
            .push(monarr_core::CatalogItem {
                id: "media-550".to_string(),
                kind: MediaKind::Movie,
                title: "Fight Club".to_string(),
                year: Some(1999),
                external_id: Some("tmdb:550".to_string()),
                monitored: true,
                quality_profile: "HD-1080p".to_string(),
                root_path: std::path::PathBuf::from("/media/movies"),
                status: "available".to_string(),
                metadata_json: json!({}),
                created_at: now,
                updated_at: now,
            });
        ctrl.blocklist_db.lock().unwrap().1.push(json!({
            "id": 1,
            "tmdbId": 550,
            "mediaType": "movie",
            "title": "Fight Club"
        }));
        ctrl.override_rules_db.lock().unwrap().1.push(json!({
            "id": 7,
            "radarrServiceId": 0,
            "genre": "28,18",
            "profileId": 2,
            "rootFolder": "/media/movies-4k",
            "tags": [9]
        }));
        ctrl.activity_events.lock().unwrap().push(json!({
            "catalog_item_id": "media-550",
            "event_type": "media_played",
            "username": "alice",
            "user_id": "uid-alice",
            "title": "Fight Club",
            "media_kind": "movie",
            "timestamp": "2026-12-13T20:00:00Z"
        }));

        // Merge with `crate::auth::router()` to prove zero route conflict on `/api/v1/requests/blocklist/{tmdb_id}`!
        let cfg = WebConfig {
            auth_token: Some(SecretString::new("admin-tok")),
            enable_seerr_compat: false,
            enable_requests_portal: true,
            ..Default::default()
        };
        let build_native = |principal: Option<AuthPrincipal>| {
            let st = WebAppState {
                cfg: cfg.clone(),
                control: ctrl.clone(),
                mcp: None,
                events: EventBus::new(8),
            };
            crate::auth::router()
                .merge(native_requests_extensions_router())
                .nest("/seerr", router())
                .with_state(st)
                .layer(Extension(principal))
                .layer(Extension(EffectiveWebConfig(Arc::new(cfg.clone()))))
        };

        let unauth_app = build_native(None);
        let alice_app = build_native(Some(session_principal("uid-alice", "alice", 1)));
        let admin_app = build_native(Some(AuthPrincipal::admin_token()));
        let admin_hdrs = [(header::AUTHORIZATION.as_str(), "Bearer admin-tok")];

        // Fail-closed: unauth gets 401; non-operator session gets 403 on operator routes.
        let (s, _) = send_seerr_raw(
            &unauth_app,
            "GET",
            "/api/v1/requests/service-defaults",
            &[],
            None,
        )
        .await;
        assert_eq!(s, StatusCode::UNAUTHORIZED);
        let (s, _) = send_seerr_raw(
            &alice_app,
            "GET",
            "/api/v1/requests/service-defaults",
            &[],
            None,
        )
        .await;
        assert_eq!(s, StatusCode::FORBIDDEN);
        let (s, _) = send_seerr_raw(
            &alice_app,
            "POST",
            "/api/v1/requests/rules/evaluate",
            &[],
            Some(&json!({ "mediaType": "movie", "genres": ["18"] }).to_string()),
        )
        .await;
        assert_eq!(s, StatusCode::FORBIDDEN);

        // Authenticated requester CAN query single blocklist entry.
        let (s, blk) = send_seerr_raw(
            &alice_app,
            "GET",
            "/api/v1/requests/blocklist/550",
            &[],
            None,
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{blk}");
        assert_eq!(blk["tmdbId"], json!(550));

        // Admin/operator routes work with `enable_seerr_compat == false`.
        let (s, defaults) = send_seerr_raw(
            &admin_app,
            "GET",
            "/api/v1/requests/service-defaults",
            &admin_hdrs,
            None,
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{defaults}");
        assert_eq!(defaults["movie"]["server"]["id"], json!(0));
        assert_eq!(defaults["tv"]["server"]["id"], json!(0));
        assert_eq!(defaults["catalog"]["movies"], json!(1));

        let (s, eval) = send_seerr_raw(
            &admin_app,
            "POST",
            "/api/v1/requests/rules/evaluate",
            &admin_hdrs,
            Some(&json!({ "mediaType": "movie", "genres": [18] }).to_string()),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{eval}");
        assert_eq!(eval["matched"], json!(true));
        assert_eq!(eval["profileId"], json!(2));
        assert_eq!(eval["rootFolder"], json!("/media/movies-4k"));

        let (s, wd) = send_seerr_raw(
            &admin_app,
            "GET",
            "/api/v1/requests/watch-data/media-550",
            &admin_hdrs,
            None,
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{wd}");
        assert_eq!(wd["data"]["playCount"], json!(1));
        assert_eq!(wd["data"]["users"][0]["username"], json!("alice"));

        // Native DELETE /api/v1/requests/media/{media_id}/files (admin-only, works with enable_seerr_compat == false).
        ctrl.library_files.lock().unwrap().push(json!({
            "id": "mf-native-550-hd",
            "catalog_item_id": "media-550",
            "quality_label": "Bluray-1080p",
            "path": "/media/movies/Fight Club (1999)/Fight Club 1080p.mkv"
        }));
        let (s, _) = send_seerr_raw(
            &unauth_app,
            "DELETE",
            "/api/v1/requests/media/media-550/files",
            &[],
            None,
        )
        .await;
        assert_eq!(s, StatusCode::UNAUTHORIZED);
        let (s, _) = send_seerr_raw(
            &alice_app,
            "DELETE",
            "/api/v1/requests/media/media-550/files",
            &[],
            None,
        )
        .await;
        assert_eq!(s, StatusCode::FORBIDDEN);
        let (s, _) = send_seerr_raw(
            &admin_app,
            "DELETE",
            "/api/v1/requests/media/media-550/files?is_4k=maybe",
            &admin_hdrs,
            None,
        )
        .await;
        assert_eq!(s, StatusCode::BAD_REQUEST);
        let (s, preview_res) = send_seerr_raw(
            &admin_app,
            "DELETE",
            "/api/v1/requests/media/media-550/files?is_4k=false",
            &admin_hdrs,
            None,
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{preview_res}");
        assert_eq!(preview_res["dry_run"], json!(true));
        assert_eq!(preview_res["confirmation_required"], json!(true));
        let review_digest = preview_res["review_digest"].as_str().unwrap().to_string();
        assert_eq!(
            ctrl.library_files.lock().unwrap().len(),
            1,
            "default dry_run=true must not detach files"
        );

        let (s, _) = send_seerr_raw(
            &admin_app,
            "DELETE",
            "/api/v1/requests/media/media-550/files?is_4k=false&dry_run=false",
            &admin_hdrs,
            None,
        )
        .await;
        assert_eq!(
            s,
            StatusCode::BAD_REQUEST,
            "missing review_digest must fail"
        );

        let (s, _) = send_seerr_raw(
            &admin_app,
            "DELETE",
            "/api/v1/requests/media/media-550/files?is_4k=false&dry_run=false&review_digest=bad",
            &admin_hdrs,
            None,
        )
        .await;
        assert_eq!(
            s,
            StatusCode::CONFLICT,
            "stale review_digest must return 409"
        );

        *ctrl.runtime_mutations_locked.lock().unwrap() = true;
        let (s, all_preview) = send_seerr_raw(
            &admin_app,
            "DELETE",
            "/api/v1/requests/media/media-550/files",
            &admin_hdrs,
            None,
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{all_preview}");
        let all_digest = all_preview["review_digest"].as_str().unwrap().to_string();
        let (s, _) = send_seerr_raw(
            &admin_app,
            "DELETE",
            &format!(
                "/api/v1/requests/media/media-550/files?dry_run=false&review_digest={all_digest}"
            ),
            &admin_hdrs,
            None,
        )
        .await;
        assert_eq!(s, StatusCode::FORBIDDEN);
        *ctrl.runtime_mutations_locked.lock().unwrap() = false;
        let (s, detach_res) = send_seerr_raw(
            &admin_app,
            "DELETE",
            &format!("/api/v1/requests/media/media-550/files?is_4k=false&dry_run=false&review_digest={review_digest}"),
            &admin_hdrs,
            None,
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{detach_res}");
        assert_eq!(detach_res["catalog_item_id"], json!("media-550"));
        assert_eq!(detach_res["detached_count"], json!(1));
        assert_eq!(detach_res["disk_preserved"], json!(true));
        assert_eq!(detach_res["seeds_preserved"], json!(true));
        assert!(
            ctrl.deleted_media_db.lock().unwrap().is_empty(),
            "native detach must NOT erase Seerr media state"
        );

        // Seerr compat routes return 404 when `enable_seerr_compat == false`.
        let (s, _) = send_seerr_raw(
            &admin_app,
            "GET",
            "/seerr/api/v1/settings/public",
            &admin_hdrs,
            None,
        )
        .await;
        assert_eq!(s, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn collection_blocklist_refuses_unverified_movie_ids_and_mixed_lists() {
        let ctrl = Arc::new(SeerrCompatTestControl::new());
        let admin = direct_seerr_app(ctrl.clone(), Some(AuthPrincipal::admin_token()));
        let headers = [(header::AUTHORIZATION.as_str(), "Bearer admin-tok")];
        for (id, expected) in [
            (701, StatusCode::NOT_FOUND),
            (702, StatusCode::BAD_GATEWAY),
            (703, StatusCode::BAD_GATEWAY),
            (704, StatusCode::BAD_GATEWAY),
        ] {
            let path = format!("/api/v1/blocklist/collection/{id}");
            let (status, body) = send_seerr_raw(&admin, "POST", &path, &headers, None).await;
            assert_eq!(status, expected, "{body}");
        }
        let path = "/api/v1/blocklist/collection/10";
        for body in [
            r#"{"movieIds":[1,0]}"#,
            r#"{"parts":[{"id":1,"mediaType":"tv"}]}"#,
            r#"{"parts":[]}"#,
            r#"{"parts":[1],"movieIds":[2]}"#,
        ] {
            let (status, _) = send_seerr_raw(&admin, "POST", path, &headers, Some(body)).await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
        }
        let user = direct_seerr_app(
            ctrl.clone(),
            Some(session_principal("uid-alice", "alice", 1)),
        );
        let (status, _) = send_seerr_raw(&user, "POST", path, &[], None).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(ctrl.blocklist_db.lock().unwrap().1.is_empty());
    }

    #[tokio::test]
    async fn p08_track4b1_seerr_21_required_routes_work_and_enforce_admin_and_mutation_lock() {
        let ctrl = Arc::new(SeerrCompatTestControl::new());
        let now = chrono::Utc::now();
        ctrl.library_items.lock().unwrap().extend([
            monarr_core::CatalogItem {
                id: "media-550".to_string(),
                kind: MediaKind::Movie,
                title: "Fight Club".to_string(),
                year: Some(1999),
                external_id: Some("tmdb:550".to_string()),
                monitored: true,
                quality_profile: "HD-1080p".to_string(),
                root_path: std::path::PathBuf::from("/media/movies"),
                status: "available".to_string(),
                metadata_json: json!({}),
                created_at: now,
                updated_at: now,
            },
            monarr_core::CatalogItem {
                id: "media-tv-95396".to_string(),
                kind: MediaKind::Tv,
                title: "Severance".to_string(),
                year: Some(2022),
                external_id: Some("tmdb:95396".to_string()),
                monitored: true,
                quality_profile: "HD-1080p".to_string(),
                root_path: std::path::PathBuf::from("/media/tv"),
                status: "available".to_string(),
                metadata_json: json!({ "tvdb_id": 371980 }),
                created_at: now,
                updated_at: now,
            },
        ]);
        ctrl.library_files.lock().unwrap().push(json!({
            "id": "mf-550-1",
            "catalog_item_id": "media-550",
            "path": "/media/movies/Fight Club (1999)/Fight Club.mkv"
        }));
        ctrl.activity_events.lock().unwrap().push(json!({
            "catalog_item_id": "media-550",
            "event_type": "media_played",
            "username": "alice",
            "user_id": "uid-alice",
            "title": "Fight Club",
            "media_kind": "movie",
            "timestamp": "2026-12-13T21:00:00Z"
        }));
        ctrl.override_rules_db.lock().unwrap().1.push(json!({
            "id": 1,
            "radarrServiceId": 0,
            "language": "en",
            "profileId": 2,
            "rootFolder": "/media/movies",
            "tags": [3]
        }));

        let alice_app = direct_seerr_app(
            ctrl.clone(),
            Some(session_principal("uid-alice", "alice", 1)),
        );
        let admin_app = direct_seerr_app(ctrl.clone(), Some(AuthPrincipal::admin_token()));
        let admin_hdrs = [(header::AUTHORIZATION.as_str(), "Bearer admin-tok")];

        // 1. settings/public + native Radarr/Sonarr service projections (6 routes).
        let (s, pub_cfg) = send_seerr_raw(
            &admin_app,
            "GET",
            "/api/v1/settings/public",
            &admin_hdrs,
            None,
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{pub_cfg}");
        assert_eq!(pub_cfg["initialized"], json!(true));

        let (s, r_list) = send_seerr_raw(
            &admin_app,
            "GET",
            "/api/v1/service/radarr",
            &admin_hdrs,
            None,
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(r_list[0]["id"], json!(0));

        let (s, r_det) = send_seerr_raw(
            &admin_app,
            "GET",
            "/api/v1/service/radarr/0",
            &admin_hdrs,
            None,
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(r_det["server"]["id"], json!(0));
        assert!(!r_det["profiles"].as_array().unwrap().is_empty());

        let (s, _) = send_seerr_raw(
            &admin_app,
            "GET",
            "/api/v1/service/radarr/99",
            &admin_hdrs,
            None,
        )
        .await;
        assert_eq!(s, StatusCode::NOT_FOUND);

        let (s, s_list) = send_seerr_raw(
            &admin_app,
            "GET",
            "/api/v1/service/sonarr",
            &admin_hdrs,
            None,
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(s_list[0]["id"], json!(0));

        let (s, s_det) = send_seerr_raw(
            &admin_app,
            "GET",
            "/api/v1/service/sonarr/0",
            &admin_hdrs,
            None,
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(s_det["rootFolders"][0]["path"], json!("/media/tv"));

        let (s, s_lookup) = send_seerr_raw(
            &admin_app,
            "GET",
            "/api/v1/service/sonarr/lookup/95396",
            &admin_hdrs,
            None,
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{s_lookup}");
        assert_eq!(s_lookup[0]["tvdbId"], json!(371980));

        // 2. Blocklist single GET + legacy /blacklist aliases + collection blocklist (7 routes).
        let (s, _) = send_seerr_raw(
            &admin_app,
            "POST",
            "/api/v1/blacklist",
            &admin_hdrs,
            Some(
                &json!({ "tmdbId": 550, "mediaType": "movie", "title": "Fight Club" }).to_string(),
            ),
        )
        .await;
        assert_eq!(s, StatusCode::CREATED);

        for uri in [
            "/api/v1/blacklist",
            "/api/v1/blocklist/550",
            "/api/v1/blacklist/550",
        ] {
            let (s, body) = send_seerr_raw(&admin_app, "GET", uri, &admin_hdrs, None).await;
            assert_eq!(s, StatusCode::OK, "{uri}: {body}");
        }
        let (s, _) = send_seerr_raw(
            &admin_app,
            "DELETE",
            "/api/v1/blacklist/550",
            &admin_hdrs,
            None,
        )
        .await;
        assert_eq!(s, StatusCode::NO_CONTENT);

        let (s, col_add) = send_seerr_raw(
            &admin_app,
            "POST",
            "/api/v1/blocklist/collection/10",
            &admin_hdrs,
            None,
        )
        .await;
        assert_eq!(s, StatusCode::CREATED, "{col_add}");
        assert_eq!(col_add["added"].as_array().unwrap().len(), 2);
        assert_eq!(col_add["added"][0]["tmdbId"], 11);
        assert_eq!(col_add["added"][0]["title"], "Star Wars");

        let (s, _) = send_seerr_raw(
            &admin_app,
            "DELETE",
            "/api/v1/blocklist/collection/10",
            &admin_hdrs,
            None,
        )
        .await;
        assert_eq!(s, StatusCode::NO_CONTENT);

        // 3. Override-rule advancedRequest evaluator (1 route).
        let (s, _) = send_seerr_raw(
            &alice_app,
            "POST",
            "/api/v1/overrideRule/advancedRequest",
            &[],
            Some(&json!({ "mediaType": "movie", "language": "en" }).to_string()),
        )
        .await;
        assert_eq!(s, StatusCode::FORBIDDEN);

        let (s, adv) = send_seerr_raw(
            &admin_app,
            "POST",
            "/api/v1/overrideRule/advancedRequest",
            &admin_hdrs,
            Some(&json!({ "mediaType": "movie", "language": "en" }).to_string()),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{adv}");
        assert_eq!(adv["matched"], json!(true));
        assert_eq!(adv["profileId"], json!(2));

        // 4. Watch data + catalog season/collection/person metadata (6 routes).
        let (s, mwd) = send_seerr_raw(
            &admin_app,
            "GET",
            "/api/v1/media/media-550/watch_data",
            &admin_hdrs,
            None,
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{mwd}");
        assert_eq!(mwd["data"]["playCount"], json!(1));

        let (s, uwd) = send_seerr_raw(
            &alice_app,
            "GET",
            "/api/v1/user/uid-alice/watch_data",
            &[],
            None,
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{uwd}");
        assert_eq!(uwd["playCount"], json!(1));

        let (s, _) = send_seerr_raw(
            &alice_app,
            "GET",
            "/api/v1/user/uid-bob/watch_data",
            &[],
            None,
        )
        .await;
        assert_eq!(s, StatusCode::FORBIDDEN);

        let (s, season) = send_seerr_raw(
            &admin_app,
            "GET",
            "/api/v1/tv/95396/season/1",
            &admin_hdrs,
            None,
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{season}");
        assert_eq!(season["seasonNumber"], json!(1));
        assert_eq!(season["episodeCount"], 1);
        assert_eq!(season["episodes"][0]["episodeNumber"], 1);
        assert_eq!(season["episodes"][0]["showId"], 95396);

        let (s, coll) = send_seerr_raw(
            &admin_app,
            "GET",
            "/api/v1/collection/10",
            &admin_hdrs,
            None,
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{coll}");
        assert_eq!(coll["parts"].as_array().unwrap().len(), 2);

        let (s, person) =
            send_seerr_raw(&admin_app, "GET", "/api/v1/person/7467", &admin_hdrs, None).await;
        assert_eq!(s, StatusCode::OK, "{person}");
        assert_eq!(person["name"], json!("David Fincher"));

        let (s, credits) = send_seerr_raw(
            &admin_app,
            "GET",
            "/api/v1/person/7467/combined_credits",
            &admin_hdrs,
            None,
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{credits}");
        assert_eq!(credits["crew"].as_array().unwrap().len(), 1);
        assert_eq!(credits["crew"][0]["mediaType"], "movie");

        // 5. Safe admin DELETE /api/v1/media/{mediaId}/file (1 route):
        //    delegates strictly to `detach_catalog_item_files`, never swallows errors,
        //    never calls `seerr_media_delete`, enforces admin + mutation lock + ambiguity guards.
        ctrl.library_items.lock().unwrap().extend([
            monarr_core::CatalogItem {
                id: "media-ambig-m".to_string(),
                kind: MediaKind::Movie,
                title: "Ambig Movie".to_string(),
                year: Some(2021),
                external_id: Some("tmdb:777".to_string()),
                monitored: true,
                quality_profile: "HD-1080p".to_string(),
                root_path: std::path::PathBuf::from("/media/movies"),
                status: "available".to_string(),
                metadata_json: json!({ "tmdb_id": 777 }),
                created_at: now,
                updated_at: now,
            },
            monarr_core::CatalogItem {
                id: "media-ambig-tv".to_string(),
                kind: MediaKind::Tv,
                title: "Ambig TV".to_string(),
                year: Some(2021),
                external_id: Some("tmdb:777".to_string()),
                monitored: true,
                quality_profile: "HD-1080p".to_string(),
                root_path: std::path::PathBuf::from("/media/tv"),
                status: "available".to_string(),
                metadata_json: json!({ "tmdb_id": 777 }),
                created_at: now,
                updated_at: now,
            },
        ]);
        let (s, _) = send_seerr_raw(
            &alice_app,
            "DELETE",
            "/api/v1/media/media-550/file",
            &[],
            None,
        )
        .await;
        assert_eq!(s, StatusCode::FORBIDDEN);

        // Ambiguous numeric TMDB ID -> 409 CONFLICT, zero mutations.
        let (s, _) = send_seerr_raw(
            &admin_app,
            "DELETE",
            "/api/v1/media/777/file",
            &admin_hdrs,
            None,
        )
        .await;
        assert_eq!(s, StatusCode::CONFLICT);
        assert!(ctrl.detached_media_calls.lock().unwrap().is_empty());

        // Forced DB error -> 500 redacted (never swallowed!).
        *ctrl.detach_error_override.lock().unwrap() = Some(MonarrError::Database(
            "sqlite disk I/O error /secret/path".into(),
        ));
        let (s, db_err_body) = send_seerr_raw(
            &admin_app,
            "DELETE",
            "/api/v1/media/media-550/file",
            &admin_hdrs,
            None,
        )
        .await;
        assert_eq!(s, StatusCode::INTERNAL_SERVER_ERROR, "{db_err_body}");
        assert!(!db_err_body.to_string().contains("/secret/path"));

        // Locked runtime mutations -> 403 FORBIDDEN, zero mutations.
        *ctrl.runtime_mutations_locked.lock().unwrap() = true;
        let (s, _) = send_seerr_raw(
            &admin_app,
            "DELETE",
            "/api/v1/media/media-550/file",
            &admin_hdrs,
            None,
        )
        .await;
        assert_eq!(s, StatusCode::FORBIDDEN);
        assert!(ctrl.detached_media_calls.lock().unwrap().is_empty());

        // Unlocked admin -> 204 NO_CONTENT, detaches file, preserves Seerr media & requests!
        *ctrl.runtime_mutations_locked.lock().unwrap() = false;
        let (s, _) = send_seerr_raw(
            &admin_app,
            "DELETE",
            "/api/v1/media/media-550/file?is4k=false",
            &admin_hdrs,
            None,
        )
        .await;
        assert_eq!(s, StatusCode::NO_CONTENT);
        {
            let calls = ctrl.detached_media_calls.lock().unwrap();
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0], ("media-550".to_string(), Some(false)));
        }
        assert!(
            ctrl.deleted_media_db.lock().unwrap().is_empty(),
            "DELETE /api/v1/media/{{id}}/file must NEVER call seerr_media_delete"
        );
        let (s, media_still_present) =
            send_seerr_raw(&admin_app, "GET", "/api/v1/media", &admin_hdrs, None).await;
        assert_eq!(s, StatusCode::OK);
        assert!(
            media_still_present["results"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["id"] == json!("media-550")),
            "media-550 must remain in Seerr media list after file detach"
        );
    }

    #[tokio::test]
    async fn p08a_seerr_external_auth_linked_accounts_imports_and_uniform_reset() {
        let ctrl = Arc::new(SeerrCompatTestControl::new());
        *ctrl.users_override.lock().unwrap() = Some(vec![
            json!({
                "id": "uid-alice",
                "username": "alice",
                "email": "alice@example.test",
                "role": "requester",
                "permissions": 16,
            }),
            json!({
                "id": "uid-bob",
                "username": "bob",
                "email": "bob@example.test",
                "role": "requester",
                "permissions": 16,
            }),
        ]);
        *ctrl.jellyfin_accounts_db.lock().unwrap() = vec![
            (
                "jf-srv-a".to_string(),
                "jf-101".to_string(),
                "twin-jf".to_string(),
                "CorrectJfPass!1".to_string(),
                false,
                None,
            ),
            (
                "jf-srv-b".to_string(),
                "jf-101".to_string(),
                "twin-jf".to_string(),
                "CorrectJfPass!2".to_string(),
                true,
                None,
            ),
        ];

        let admin_app = direct_seerr_app(ctrl.clone(), Some(AuthPrincipal::admin_token()));
        let admin_hdrs = [(header::AUTHORIZATION.as_str(), "Bearer admin-tok")];
        let alice_app = direct_seerr_app(
            ctrl.clone(),
            Some(session_principal("uid-alice", "alice", 16)),
        );
        let anon_app = direct_seerr_app(ctrl.clone(), None);

        // 1) POST /api/v1/auth/jellyfin: auto_create=false fails closed (401 without echoing secret);
        //    auto_create=true on server B signs in as Requester (never Admin) with HttpOnly cookie + no-store.
        let (s, err_body) = send_seerr_raw(
            &anon_app,
            "POST",
            "/api/v1/auth/jellyfin",
            &[],
            Some(
                &json!({
                    "username": "twin-jf",
                    "password": "CorrectJfPass!1",
                    "serverId": "jf-srv-a"
                })
                .to_string(),
            ),
        )
        .await;
        assert_eq!(s, StatusCode::UNAUTHORIZED);
        assert!(!err_body.to_string().contains("CorrectJfPass!1"));

        let resp_ok = anon_app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/auth/jellyfin")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "username": "twin-jf",
                            "password": "CorrectJfPass!2",
                            "serverId": "jf-srv-b"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp_ok.status(), StatusCode::OK);
        let set_cookie = resp_ok
            .headers()
            .get(header::SET_COOKIE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(set_cookie.contains("monarr_session="));
        assert!(set_cookie.contains("HttpOnly"));
        assert_eq!(
            resp_ok
                .headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("private, no-store")
        );

        // 2) Linked accounts: Alice can link Plex & Jellyfin on her own account, cannot modify Bob's (403),
        //    and Bob cannot hijack Alice's linked external identity (409 CONFLICT).
        let (s, plex_link) = send_seerr_raw(
            &alice_app,
            "POST",
            "/api/v1/user/uid-alice/settings/linked-accounts/plex",
            &[],
            Some(&json!({ "authToken": "plex-tok-a", "serverId": "plex-srv-1", "plexUserId": "plex-101" }).to_string()),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{plex_link}");
        assert_eq!(plex_link["linked"], json!(true));

        let (s, _) = send_seerr_raw(
            &alice_app,
            "POST",
            "/api/v1/user/uid-bob/settings/linked-accounts/plex",
            &[],
            Some(&json!({ "authToken": "plex-tok-x", "serverId": "plex-srv-1" }).to_string()),
        )
        .await;
        assert_eq!(s, StatusCode::FORBIDDEN);

        let bob_app = direct_seerr_app(ctrl.clone(), Some(session_principal("uid-bob", "bob", 16)));
        let (s, hijack) = send_seerr_raw(
            &bob_app,
            "POST",
            "/api/v1/user/uid-bob/settings/linked-accounts/plex",
            &[],
            Some(&json!({ "serverId": "plex-srv-1", "plexUserId": "plex-101", "authToken": "plex-tok-b" }).to_string()),
        )
        .await;
        assert_eq!(s, StatusCode::CONFLICT, "{hijack}");

        // Link two Jellyfin servers to Alice; ambiguous DELETE fails closed (409), disambiguated DELETE returns 204.
        for sid in ["jf-srv-a", "jf-srv-c"] {
            let (s, _) = send_seerr_raw(
                &alice_app,
                "POST",
                "/api/v1/user/uid-alice/settings/linked-accounts/jellyfin",
                &[],
                Some(&json!({ "username": "alice", "password": "pw", "serverId": sid, "remoteUserId": "jf-alice-1" }).to_string()),
            )
            .await;
            assert_eq!(s, StatusCode::OK);
        }
        let (s, _) = send_seerr_raw(
            &alice_app,
            "DELETE",
            "/api/v1/user/uid-alice/settings/linked-accounts/jellyfin",
            &[],
            None,
        )
        .await;
        assert_eq!(s, StatusCode::CONFLICT);
        let (s, _) = send_seerr_raw(
            &alice_app,
            "DELETE",
            "/api/v1/user/uid-alice/settings/linked-accounts/jellyfin?serverId=jf-srv-a",
            &[],
            None,
        )
        .await;
        assert_eq!(s, StatusCode::NO_CONTENT);
        let (s, _) = send_seerr_raw(
            &alice_app,
            "DELETE",
            "/api/v1/user/uid-alice/settings/linked-accounts/plex",
            &[],
            None,
        )
        .await;
        assert_eq!(s, StatusCode::NO_CONTENT);

        // 3) Import routes require admin/MANAGE_USERS (non-admin requester and static x-api-key get 403).
        for uri in [
            "/api/v1/user/import-from-plex",
            "/api/v1/user/import-from-jellyfin",
        ] {
            let (s, _) = send_seerr_raw(&alice_app, "POST", uri, &[], Some("{}")).await;
            assert_eq!(s, StatusCode::FORBIDDEN, "{uri} must deny requester");
            let (s, _) = send_seerr_raw(
                &anon_app,
                "POST",
                uri,
                &[("x-api-key", "seerr-secret")],
                Some("{}"),
            )
            .await;
            assert_eq!(
                s,
                StatusCode::FORBIDDEN,
                "{uri} must deny static compat key"
            );
        }
        let (s, imp_plex) = send_seerr_raw(
            &admin_app,
            "POST",
            "/api/v1/user/import-from-plex",
            &admin_hdrs,
            Some(&json!({ "serverId": "plex-srv-1", "plexIds": ["p-1", "p-2"] }).to_string()),
        )
        .await;
        assert_eq!(s, StatusCode::CREATED, "{imp_plex}");
        assert_eq!(imp_plex["imported"], json!(2));

        let (s, imp_jf) = send_seerr_raw(
            &admin_app,
            "POST",
            "/api/v1/user/import-from-jellyfin",
            &admin_hdrs,
            Some(&json!({ "serverId": "jf-srv-a", "jellyfinUserIds": ["j-1"] }).to_string()),
        )
        .await;
        assert_eq!(s, StatusCode::CREATED, "{imp_jf}");
        assert_eq!(imp_jf["imported"], json!(1));

        // 4) Password reset endpoint returns uniform 200 {"status":"ok"} + private, no-store
        //    even when delivery backend fails privately (never leaks email existence or SMTP error).
        *ctrl.reset_error_override.lock().unwrap() = Some(MonarrError::Network(
            "smtp 550 delivery rejected /var/private/path".into(),
        ));
        let reset_fail_resp = anon_app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/auth/reset-password")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({ "email": "alice@example.test" }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(reset_fail_resp.status(), StatusCode::OK);
        assert_eq!(
            reset_fail_resp
                .headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("private, no-store")
        );
        let reset_bytes = axum::body::to_bytes(reset_fail_resp.into_body(), 4096)
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&reset_bytes).unwrap(),
            json!({ "status": "ok" })
        );
    }
}

#[cfg(test)]
mod session_tests;
