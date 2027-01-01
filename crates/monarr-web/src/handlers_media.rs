//! Library, TV, movie, metadata, Plex, artwork, wanted, activity, profiles, naming, requests, and retention REST handlers.

use crate::auth;
use crate::handlers_transfers::{cache_and_redact_search_urls, resolve_cached_search_url};
use crate::middleware::{
    bytes_json_response, catalog_err_response, catalog_json_control_result, check_auth,
    json_control_result, json_err, monarr_err_response, parse_optional_json_body,
};
use crate::{is_cacheable_unreleased_stage, media_kind_cache_key, WebAppState, WebReadCache};
use axum::extract::Extension;
use axum::extract::Path as AxumPath;
use axum::extract::Query;
use axum::extract::State;
use axum::http::header;
use axum::http::HeaderMap;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::response::Response;
use axum::Json;
use monarr_core::CatalogItem;
use monarr_core::MediaKind;
use monarr_core::Result;
use monarr_scoring::parse_episode_title;
use monarr_scoring::parse_movie_title;
use serde::Deserialize;
use serde_json::json;
use serde_json::Value;
use std::sync::Arc;

fn is_unsafe_unsigned_artwork_url(s: &str) -> bool {
    let trimmed = s.trim();
    let Some(pos) = trimmed.find("/api/v1/artwork/") else {
        return false;
    };
    let after = &trimmed[pos..];
    let after = after.split('#').next().unwrap_or(after);
    let Some((_, query)) = after.split_once('?') else {
        return true;
    };
    !query.split('&').any(|pair| {
        pair.strip_prefix("sig=")
            .is_some_and(|val| !val.trim().is_empty())
    })
}

pub(crate) fn sanitize_unsigned_artwork_urls(val: &mut Value) {
    match val {
        Value::String(s) => {
            if is_unsafe_unsigned_artwork_url(s) {
                *val = Value::Null;
            }
        }
        Value::Array(arr) => {
            for item in arr {
                sanitize_unsigned_artwork_urls(item);
            }
        }
        Value::Object(map) => {
            map.retain(|_, v| !matches!(v, Value::String(s) if is_unsafe_unsigned_artwork_url(s)));
            for (_, v) in map.iter_mut() {
                sanitize_unsigned_artwork_urls(v);
            }
        }
        _ => {}
    }
}

pub(crate) fn enrich_library_item_value(
    item: &CatalogItem,
    now: chrono::DateTime<chrono::Utc>,
) -> Value {
    let (avail_state, eff_date) = classify_movie_availability(item, now);
    let mut val = serde_json::to_value(item).unwrap_or(Value::Null);
    if let Some(obj) = val.as_object_mut() {
        obj.insert("availability_state".into(), json!(avail_state));
        obj.insert("effective_release_date".into(), json!(eff_date));
        obj.entry("bucket_id".to_string()).or_insert(Value::Null);
    }
    sanitize_unsigned_artwork_urls(&mut val);
    val
}

pub(crate) fn apply_plex_enrichment_to_value(val: &mut Value, item_id: &str, art_enrich: &Value) {
    let mode = art_enrich
        .get("artwork_mode")
        .and_then(Value::as_str)
        .unwrap_or("fallback");
    let Some(entry) = art_enrich.get("items").and_then(|m| m.get(item_id)) else {
        sanitize_unsigned_artwork_urls(val);
        return;
    };
    let Some(obj) = val.as_object_mut() else {
        return;
    };

    if let Some(px) = entry.get("plex") {
        obj.insert("plex".to_string(), px.clone());
    } else if entry.get("matched").is_some() {
        obj.insert("plex".to_string(), entry.clone());
    }

    if let Some(signed_poster) = entry
        .get("signed_poster_url")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && !is_unsafe_unsigned_artwork_url(s))
    {
        if let Some(meta) = obj.get_mut("metadata_json").and_then(Value::as_object_mut) {
            meta.insert("poster_url".to_string(), json!(signed_poster));
        }
    } else if !mode.eq_ignore_ascii_case("off") {
        if let Some(signed_legacy) = entry
            .get("signed_artwork_url")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty() && !is_unsafe_unsigned_artwork_url(s))
        {
            let has_native_poster = obj
                .get("metadata_json")
                .and_then(|m| m.get("poster_url"))
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty() && !is_unsafe_unsigned_artwork_url(s));
            if mode.eq_ignore_ascii_case("prefer_plex") || !has_native_poster {
                if let Some(meta) = obj.get_mut("metadata_json").and_then(Value::as_object_mut) {
                    meta.insert("poster_url".to_string(), json!(signed_legacy));
                }
            }
        }
    }

    if let Some(signed_fanart) = entry
        .get("signed_fanart_url")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && !is_unsafe_unsigned_artwork_url(s))
    {
        if let Some(meta) = obj.get_mut("metadata_json").and_then(Value::as_object_mut) {
            meta.insert("fanart_url".to_string(), json!(signed_fanart));
        }
    }

    if entry.get("poster_source").is_some()
        || entry.get("fanart_source").is_some()
        || entry.get("poster_pinned").is_some()
        || entry.get("fanart_pinned").is_some()
    {
        obj.insert(
            "artwork".to_string(),
            json!({
                "poster_source": entry.get("poster_source").cloned().unwrap_or(Value::Null),
                "fanart_source": entry.get("fanart_source").cloned().unwrap_or(Value::Null),
                "poster_pinned": entry.get("poster_pinned").and_then(Value::as_bool).unwrap_or(false),
                "fanart_pinned": entry.get("fanart_pinned").and_then(Value::as_bool).unwrap_or(false),
            }),
        );
    }
    sanitize_unsigned_artwork_urls(val);
}

mod window;

#[derive(Debug, Default, Deserialize)]
pub(crate) struct LibraryParams {
    #[serde(default)]
    index: bool,
    cursor: Option<String>,
    positions: Option<String>,
    check_revision: Option<String>,
    #[serde(default)]
    summary: bool,
    kind: Option<String>,
    q: Option<String>,
    availability: Option<String>,
    status: Option<String>,
    bucket_id: Option<String>,
    offset: Option<usize>,
    limit: Option<usize>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct UnifiedSearchParams {
    q: Option<String>,
    sources: Option<String>,
    #[serde(default)]
    youtube_all: bool,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ExplainParams {
    title: Option<String>,
    profile: Option<String>,
    kind: Option<String>,
    size_bytes: Option<u64>,
    tags: Option<String>,
    protocol: Option<String>,
    is_anime: Option<bool>,
    original_language: Option<String>,
    format: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct CalendarParams {
    start: Option<String>,
    end: Option<String>,
    include_unmonitored: Option<bool>,
    horizon_overlay: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct KindQueryParams {
    kind: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct WantedParams {
    pub(crate) kind: Option<String>,
    pub(crate) stage: Option<String>,
    pub(crate) q: Option<String>,
    pub(crate) offset: Option<usize>,
    pub(crate) limit: Option<usize>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct HistoryParams {
    offset: Option<u32>,
    q: Option<String>,
    indexer: Option<String>,
    item_id: Option<String>,
    limit: Option<usize>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct BlocklistParams {
    offset: Option<u32>,
    q: Option<String>,
    indexer: Option<String>,
    item_id: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct TvMonitorBody {
    monitor_type: String,
}

#[derive(Debug, Deserialize)]
pub(crate) struct NodeMonitorBody {
    monitored: bool,
}

#[derive(Debug, Deserialize)]
struct RenameApplyBody {
    dry_run: Option<bool>,
}

/// Canonical 6-state availability classification for UI badges & filtering,
/// delegated to `monarr_core::classify_movie_availability_state`.
fn classify_movie_availability(
    item: &CatalogItem,
    now: chrono::DateTime<chrono::Utc>,
) -> (&'static str, Option<String>) {
    monarr_core::classify_movie_availability_state(item, now)
}

#[derive(Deserialize)]
pub(crate) struct QualityQuery {
    revision: Option<String>,
}

pub(crate) async fn api_library_quality(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(p): Query<QualityQuery>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let Some(revision) = p.revision else {
        return json_control_result(st.control.library_quality().await);
    };
    if let Err(resp) = window::verify(&st, &revision).await {
        return resp;
    }
    let result = st.control.library_quality().await;
    if let Err(resp) = window::verify(&st, &revision).await {
        return resp;
    }
    json_control_result(result)
}

pub(crate) async fn api_library_duplicates(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Json(request): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let principal = crate::handlers_transfers::derive_web_principal(&st.cfg, &headers);
    let apply = matches!(
        request["action"].as_str(),
        Some("move" | "restore" | "delete")
    );
    let result = st.control.library_duplicates(&principal, request).await;
    if apply {
        // An interrupted operation may have reached the journal or catalog.
        cache.invalidate_library_and_wanted().await;
    }
    match result {
        Ok(value) => Json(value).into_response(),
        Err(e) => crate::handlers_transfers::review_conflict_or_err(&e),
    }
}

pub(crate) async fn api_library_cleanup(
    State(st): State<WebAppState>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let principal = crate::handlers_transfers::derive_web_principal(&st.cfg, &headers);
    json_control_result(st.control.library_cleanup(&principal, None).await)
}

pub(crate) async fn api_library_cleanup_action(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Json(request): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let principal = crate::handlers_transfers::derive_web_principal(&st.cfg, &headers);
    let mutating = matches!(request["action"].as_str(), Some("delete" | "reconcile"));
    let result = st.control.library_cleanup(&principal, Some(request)).await;
    // A job may run with no browser open. Catalog readers check the same
    // durable stamp, so neither a final poll nor repeated flushes are needed.
    let stamp = cache.sync_catalog(&st).await;
    if mutating && !matches!(stamp, Ok(Some(_))) {
        cache.invalidate_library_and_wanted().await;
    }
    match result {
        Ok(mut value) => {
            if let (Ok(Some(revision)), Some(obj)) = (stamp, value.as_object_mut()) {
                obj.insert("catalog_revision".into(), json!(revision));
            }
            Json(value).into_response()
        }
        Err(e) => crate::handlers_transfers::review_conflict_or_err(&e),
    }
}

pub(crate) async fn api_library_storage(
    State(st): State<WebAppState>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let principal = crate::handlers_transfers::derive_web_principal(&st.cfg, &headers);
    json_control_result(st.control.library_storage(&principal, None).await)
}

pub(crate) async fn api_library_storage_review(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(request): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let principal = crate::handlers_transfers::derive_web_principal(&st.cfg, &headers);
    json_control_result(st.control.library_storage(&principal, Some(request)).await)
}

pub(crate) async fn api_library_list(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(p): Query<LibraryParams>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let kind = match parse_optional_media_kind(p.kind.as_deref()) {
        Ok(k) => k,
        Err(resp) => return resp,
    };
    if let Some(k) = kind {
        let required = match k.catalog_module() {
            Ok(module) => module,
            Err(e) => return monarr_err_response(&e),
        };
        if let Err(e) = st.control.require_module_enabled(required).await {
            return monarr_err_response(&e);
        }
    }
    let q_needle =
        p.q.as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_ascii_lowercase);
    let avail_filter = p
        .availability
        .as_deref()
        .or(p.status.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);
    let bucket_filter = p
        .bucket_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    if let Some(revision) = &p.check_revision {
        return match window::verify(&st, revision).await {
            Ok(()) => Json(json!({"revision": revision})).into_response(),
            Err(resp) => resp,
        };
    }
    let now = chrono::Utc::now();
    let matches_row = |item: &CatalogItem, bucket: Option<&String>| {
        kind.is_none_or(|k| item.kind == k)
            && bucket_filter.as_ref().is_none_or(|bf| bucket == Some(bf))
            && q_needle.as_ref().is_none_or(|q| {
                let title_match = item.title.to_ascii_lowercase().contains(q);
                let ext_match = item
                    .external_id
                    .as_deref()
                    .is_some_and(|e| e.to_ascii_lowercase().contains(q));
                let path_match = item
                    .root_path
                    .to_string_lossy()
                    .to_ascii_lowercase()
                    .contains(q);
                title_match || ext_match || path_match
            })
            && avail_filter.as_ref().is_none_or(|af| {
                let (avail_state, _) = classify_movie_availability(item, now);
                match af.as_str() {
                    "on_disk" | "available" => avail_state == "on_disk",
                    "missing_released" | "wanted" => avail_state == "missing_released",
                    "unreleased" => matches!(avail_state, "in_cinemas" | "upcoming" | "tba"),
                    "in_cinemas" => avail_state == "in_cinemas",
                    "upcoming" => avail_state == "upcoming",
                    "tba" => avail_state == "tba",
                    "unmonitored" => avail_state == "unmonitored",
                    other => item.status.eq_ignore_ascii_case(other),
                }
            })
    };
    if p.index || p.cursor.is_some() || p.positions.is_some() {
        match cache.sync_catalog(&st).await {
            Ok(Some(revision)) => {
                return window::read(&st, &cache, &p, revision, matches_row).await;
            }
            Ok(None) if p.cursor.is_none() && p.positions.is_none() => {} // legacy backend
            Ok(None) => return window::stale(),
            Err(e) => return monarr_err_response(&e),
        }
    }
    let has_paging = p.offset.is_some() || p.limit.is_some();

    if !p.summary
        && kind.is_none()
        && q_needle.is_none()
        && avail_filter.is_none()
        && bucket_filter.is_none()
        && !has_paging
    {
        return match cache.get_library_full_json(&st).await {
            Ok(bytes) => bytes_json_response((*bytes).clone()),
            Err(e) => monarr_err_response(&e),
        };
    }

    let items = match cache.get_library_all(&st).await {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };
    let item_buckets = if p.summary && bucket_filter.is_none() {
        Default::default()
    } else {
        cache.get_catalog_item_buckets(&st).await
    };
    let matched = items
        .iter()
        .filter(|item| matches_row(item, item_buckets.get(&item.id)));

    // Summaries cover the entire visible, filtered result before pagination.
    if p.summary {
        let (mut total, mut tv, mut movies) = (0usize, 0usize, 0usize);
        for item in matched {
            total += 1;
            match item.kind {
                MediaKind::Tv => tv += 1,
                MediaKind::Movie => movies += 1,
                _ => {}
            }
        }
        return Json(json!({"total": total, "tv": tv, "movies": movies})).into_response();
    }
    let matched: Vec<&CatalogItem> = matched.collect();
    let total = matched.len();
    let (art_enrich, tags) = tokio::join!(
        cache.get_library_artwork_enrichment(&st),
        cache.get_library_tags(&st)
    );
    let tv_tags = if kind.is_some_and(|k| k != MediaKind::Tv) {
        Value::Null
    } else {
        tags.tv_tags.clone()
    };
    let movie_tags = if kind.is_some_and(|k| k != MediaKind::Movie) {
        Value::Null
    } else {
        tags.movie_tags.clone()
    };
    let clamped_limit = p.limit.map(|lim| lim.clamp(1, 500));
    let offset = p.offset.unwrap_or(0);
    let enriched: Vec<Value> = matched
        .into_iter()
        .skip(offset)
        .take(clamped_limit.unwrap_or(total))
        .map(|item| {
            let mut val = enrich_library_item_value(item, now);
            tags.apply(item, &mut val);
            apply_plex_enrichment_to_value(&mut val, &item.id, &art_enrich);
            if let Some(obj) = val.as_object_mut() {
                obj.insert(
                    "bucket_id".to_string(),
                    item_buckets
                        .get(&item.id)
                        .cloned()
                        .map(Value::String)
                        .unwrap_or(Value::Null),
                );
            }
            val
        })
        .collect();
    let mut payload = json!({
        "items": enriched,
        "total": total,
        "tv_tags": tv_tags,
        "movie_tags": movie_tags,
    });
    if has_paging {
        payload["offset"] = json!(offset);
    }
    if let Some(lim) = clamped_limit {
        payload["limit"] = json!(lim);
    }
    Json(payload).into_response()
}

pub(crate) async fn api_library_add(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.add_library_item(body).await {
        Ok(item) => {
            cache.invalidate_library_and_wanted().await;
            let mut val = serde_json::to_value(&item).unwrap_or(Value::Null);
            let buckets = st.control.catalog_item_buckets().await.unwrap_or_default();
            if let Some(obj) = val.as_object_mut() {
                obj.insert(
                    "bucket_id".to_string(),
                    buckets
                        .get(&item.id)
                        .cloned()
                        .map(Value::String)
                        .unwrap_or(Value::Null),
                );
            }
            sanitize_unsigned_artwork_urls(&mut val);
            (StatusCode::CREATED, Json(val)).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MonitorSelection {
    revision: String,
    item_ids: Vec<String>,
    monitored: bool,
}

/// Only accept IDs from the same visible, deduplicated list used for review.
/// Never expand an empty or partially unavailable selection into a wider edit.
pub(crate) async fn api_library_monitor_selection(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Json(body): Json<MonitorSelection>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let requested = body.item_ids.len();
    let ids: std::collections::HashSet<_> = body.item_ids.iter().map(String::as_str).collect();
    if ids.is_empty() || ids.len() != requested || ids.iter().any(|id| id.trim().is_empty()) {
        return json_err(StatusCode::BAD_REQUEST, "Select distinct library titles.");
    }
    match cache.sync_catalog(&st).await {
        Ok(Some(revision)) if revision == body.revision => {}
        Ok(_) => return window::stale(),
        Err(e) => return monarr_err_response(&e),
    }
    let catalog = match cache.catalog_window(&st).await {
        Ok(c) => c,
        Err(e) => return monarr_err_response(&e),
    };
    let items: Vec<_> = catalog
        .items
        .iter()
        .filter(|item| ids.contains(item.id.as_str()))
        .collect();
    if items.len() != requested {
        return window::stale();
    }
    match st
        .control
        .set_library_monitoring(&body.revision, &items, body.monitored)
        .await
    {
        Ok(Some(updated)) => {
            if updated > 0 {
                cache.invalidate_library_and_wanted().await;
            }
            Json(json!({"requested":requested, "updated":updated, "monitored":body.monitored}))
                .into_response()
        }
        Ok(None) => window::stale(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_library_update(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.update_library_item(&id, body).await {
        Ok(mut v) => {
            cache.invalidate_library_and_wanted().await;
            sanitize_unsigned_artwork_urls(&mut v);
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_buckets_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.list_buckets().await)
}

pub(crate) async fn api_buckets_create(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.create_bucket(body).await {
        Ok(v) => {
            cache.invalidate_library_and_wanted().await;
            (StatusCode::CREATED, Json(v)).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_buckets_update(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.update_bucket(&id, body).await {
        Ok(v) => {
            cache.invalidate_library_and_wanted().await;
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_buckets_delete(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.delete_bucket(&id).await {
        Ok(v) => {
            cache.invalidate_library_and_wanted().await;
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_unified_search(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(p): Query<UnifiedSearchParams>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let q = p.q.as_deref().map(str::trim).unwrap_or("");
    if q.is_empty() {
        return json_err(StatusCode::BAD_REQUEST, "query 'q' cannot be empty");
    }
    // Only pass the browser's primary language hint to the local directory.
    let language = headers
        .get(header::ACCEPT_LANGUAGE)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.split(['-', ',', ';']).next())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    json_control_result(
        st.control
            .unified_search_with_options(q, p.sources.as_deref(), p.youtube_all, language)
            .await,
    )
}

pub(crate) async fn api_unified_search_add(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.unified_search_add(body).await {
        Ok(v) => {
            cache.invalidate_library_and_wanted().await;
            (StatusCode::CREATED, Json(v)).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_library_discover(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let payload = match parse_optional_json_body(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    match st.control.discover_library(payload).await {
        Ok(v) => {
            cache.invalidate_library_and_wanted().await;
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

fn parse_optional_media_kind(
    kind: Option<&str>,
) -> std::result::Result<Option<MediaKind>, Response> {
    match kind.map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) => MediaKind::parse(s)
            .filter(|k| !k.is_restricted())
            .map(Some)
            .ok_or_else(|| json_err(StatusCode::BAD_REQUEST, format!("unknown media kind '{s}'"))),
        None => Ok(None),
    }
}

pub(crate) async fn api_calendar(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<CalendarParams>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match cache
        .get_calendar_json(
            &st,
            q.start.as_deref(),
            q.end.as_deref(),
            q.include_unmonitored.unwrap_or(false),
            q.horizon_overlay.as_deref(),
        )
        .await
    {
        Ok(bytes) => bytes_json_response((*bytes).clone()),
        Err(e) => monarr_err_response(&e),
    }
}

fn escape_native_ics_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            ';' => out.push_str("\\;"),
            ',' => out.push_str("\\,"),
            '\r' => {}
            '\n' => out.push_str("\\n"),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

fn sanitize_ics_uid_segment(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(96));
    for ch in raw.chars().take(96) {
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_') {
            out.push(ch);
        } else {
            out.push('-');
        }
    }
    if out.is_empty() {
        "event".to_string()
    } else {
        out
    }
}

fn format_calendar_item_summary(item: &Value, kind: &str) -> String {
    let title = item
        .get("title")
        .or_else(|| item.get("item_title"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Untitled Release");
    if kind.eq_ignore_ascii_case("tv") {
        let series = item
            .get("series_title")
            .or_else(|| item.get("show_title"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let season = item.get("season").and_then(Value::as_u64);
        let episode = item.get("episode").and_then(Value::as_u64);
        return match (series, season, episode) {
            (Some(s), Some(se), Some(ep)) => format!("{s} S{se:02}E{ep:02} - {title}"),
            (Some(s), _, _) => format!("{s} - {title}"),
            (None, Some(se), Some(ep)) => format!("S{se:02}E{ep:02} - {title}"),
            _ => title.to_string(),
        };
    }
    if let Some(creator) = item
        .get("artist_name")
        .or_else(|| item.get("artist"))
        .or_else(|| item.get("author_name"))
        .or_else(|| item.get("author"))
        .or_else(|| item.get("series_title"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return format!("{creator} - {title}");
    }
    title.to_string()
}

fn format_calendar_item_dt_bounds(item: &Value) -> Option<(String, String)> {
    let raw = [
        item.get("air_date_utc"),
        item.get("release_date_utc"),
        item.get("release_date"),
        item.get("air_date"),
        item.get("date"),
    ]
    .into_iter()
    .flatten()
    .filter_map(Value::as_str)
    .map(str::trim)
    .find(|s| !s.is_empty())?;

    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(raw) {
        let start_utc = dt.with_timezone(&chrono::Utc);
        let end_utc = start_utc + chrono::Duration::hours(1);
        return Some((
            format!("DTSTART:{}", start_utc.format("%Y%m%dT%H%M%SZ")),
            format!("DTEND:{}", end_utc.format("%Y%m%dT%H%M%SZ")),
        ));
    }
    let date_part = raw.get(..10).unwrap_or(raw);
    if let Ok(date) = chrono::NaiveDate::parse_from_str(date_part, "%Y-%m-%d") {
        let next_date = date.succ_opt().unwrap_or(date);
        return Some((
            format!("DTSTART;VALUE=DATE:{}", date.format("%Y%m%d")),
            format!("DTEND;VALUE=DATE:{}", next_date.format("%Y%m%d")),
        ));
    }
    None
}

pub(crate) async fn api_calendar_ics(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<CalendarParams>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let raw_bytes = match cache
        .get_calendar_json(
            &st,
            q.start.as_deref(),
            q.end.as_deref(),
            q.include_unmonitored.unwrap_or(false),
            q.horizon_overlay.as_deref(),
        )
        .await
    {
        Ok(bytes) => bytes,
        Err(e) => return monarr_err_response(&e),
    };
    let parsed: Value = match serde_json::from_slice(&raw_bytes) {
        Ok(v) => v,
        Err(e) => {
            return json_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("failed to decode calendar payload: {e}"),
            );
        }
    };
    let items = parsed
        .get("items")
        .and_then(Value::as_array)
        .or_else(|| parsed.as_array())
        .cloned()
        .unwrap_or_default();

    let dtstamp = chrono::Utc::now().format("%Y%m%dT%H%M%SZ").to_string();
    let mut ics = String::from(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//Monarr//Native Calendar//EN\r\nCALSCALE:GREGORIAN\r\nX-WR-CALNAME:Monarr Schedule\r\n",
    );

    for (idx, item) in items.iter().enumerate() {
        let kind = item
            .get("kind")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("media");
        if MediaKind::parse(kind).is_some_and(MediaKind::is_restricted) {
            continue;
        }
        let Some((dtstart, dtend)) = format_calendar_item_dt_bounds(item) else {
            continue;
        };
        let raw_uid = item
            .get("node_id")
            .or_else(|| item.get("id"))
            .or_else(|| item.get("catalog_item_id"))
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
            .or_else(|| {
                item.get("episode_compat_id")
                    .or_else(|| item.get("id"))
                    .and_then(Value::as_u64)
                    .map(|n| n.to_string())
            })
            .unwrap_or_else(|| format!("row-{idx}"));
        let safe_uid = sanitize_ics_uid_segment(&raw_uid);
        let summary = escape_native_ics_text(&format_calendar_item_summary(item, kind));
        let category = escape_native_ics_text(&kind.to_ascii_uppercase());

        ics.push_str("BEGIN:VEVENT\r\n");
        ics.push_str(&format!("UID:monarr-cal-{safe_uid}@monarr.local\r\n"));
        ics.push_str(&format!("DTSTAMP:{dtstamp}\r\n"));
        ics.push_str(&format!("{dtstart}\r\n"));
        ics.push_str(&format!("{dtend}\r\n"));
        ics.push_str(&format!("SUMMARY:{summary}\r\n"));
        if !category.is_empty() {
            ics.push_str(&format!("CATEGORIES:{category}\r\n"));
        }
        ics.push_str("END:VEVENT\r\n");
    }
    ics.push_str("END:VCALENDAR\r\n");

    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "text/calendar; charset=utf-8"),
            (header::CACHE_CONTROL, "private, no-store"),
            (header::REFERRER_POLICY, "no-referrer"),
        ],
        ics,
    )
        .into_response()
}

pub(crate) async fn api_scoring_explain(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    q_res: std::result::Result<Query<ExplainParams>, axum::extract::rejection::QueryRejection>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let Query(p) = match q_res {
        Ok(q) => q,
        Err(_) => return json_err(StatusCode::BAD_REQUEST, "invalid query parameters"),
    };
    let Some(title) = p.title.as_deref().map(str::trim).filter(|t| !t.is_empty()) else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "missing required query parameter 'title'",
        );
    };
    if p.kind.as_deref().is_some_and(|kind| {
        !matches!(
            MediaKind::parse(kind),
            Some(
                MediaKind::Tv
                    | MediaKind::Movie
                    | MediaKind::Music
                    | MediaKind::Book
                    | MediaKind::Audiobook
                    | MediaKind::Comic
                    | MediaKind::Manga
            )
        )
    }) {
        return json_err(
            StatusCode::BAD_REQUEST,
            "unsupported media kind; expected movie, tv, music, book, audiobook, comic, or manga",
        );
    }
    let ep_parsed = parse_episode_title(title);
    let mv_parsed = parse_movie_title(title);
    // Never dispatch a search, even if an older client supplies an item_id.
    let kind = p.kind.as_deref().and_then(MediaKind::parse).unwrap_or({
        if !ep_parsed.season_numbers.is_empty()
            || !ep_parsed.episode_numbers.is_empty()
            || !ep_parsed.absolute_episode_numbers.is_empty()
        {
            MediaKind::Tv
        } else {
            MediaKind::Movie
        }
    });
    let profile_ident = p.profile.as_deref().unwrap_or("default");
    let (qps_res, cfs_res, qds_res, rps_res, dps_res) = tokio::join!(
        st.control.quality_profiles_list(Some(kind)),
        st.control.custom_formats_list(Some(kind)),
        st.control.quality_definitions_list(Some(kind)),
        st.control.release_profiles_list(Some(kind)),
        st.control.delay_profiles_list(Some(kind)),
    );

    let saved_profile = qps_res
        .ok()
        .and_then(|v| v.as_array().cloned())
        .and_then(|arr| {
            let needle = profile_ident.trim().to_ascii_lowercase();
            let chosen = arr
                .iter()
                .find(|row| {
                    let rid = row.get("id").and_then(Value::as_str).unwrap_or("");
                    let rname = row.get("name").and_then(Value::as_str).unwrap_or("");
                    rid.eq_ignore_ascii_case(&needle) || rname.eq_ignore_ascii_case(&needle)
                })
                .or_else(|| (needle == "default").then(|| arr.first()).flatten())?;
            let raw_id = chosen
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or(profile_ident);
            let name = chosen
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or(profile_ident);
            let inner = chosen.get("profile_json").unwrap_or(chosen);
            monarr_scoring::ArrQualityProfile::from_canonical_or_legacy_json(
                inner, raw_id, name, kind,
            )
            .ok()
        });
    let profile_source = if saved_profile.is_some() {
        "saved"
    } else {
        "preset"
    };
    let mut profile = match saved_profile {
        Some(p) => p,
        None if matches!(
            profile_ident.trim().to_ascii_lowercase().as_str(),
            "default" | "uhd-remux" | "2160p" | "uhd" | "hd-bluray-web" | "hd-1080p"
        ) =>
        {
            monarr_scoring::ArrQualityProfile::preset(profile_ident, kind)
        }
        None if !matches!(kind, MediaKind::Movie | MediaKind::Tv)
            && matches!(
                profile_ident.trim().to_ascii_lowercase().as_str(),
                "default" | "lossless-flac" | "flac" | "mp3" | "epub" | "cbz" | "m4b" | "any"
            ) =>
        {
            let mut preset = monarr_scoring::ArrQualityProfile::preset("default", kind);
            preset.name = profile_ident.to_string();
            preset.items.clear();
            preset.language = None;
            preset
        }
        None => {
            return json_err(
                StatusCode::BAD_REQUEST,
                "Unknown quality profile for this media type",
            )
        }
    };

    let q_defs: Vec<monarr_scoring::QualityDefinition> = qds_res
        .ok()
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default()
        .into_iter()
        .filter_map(|row| serde_json::from_value(row).ok())
        .collect();
    if !q_defs.is_empty() {
        profile.apply_quality_definitions(&q_defs);
    }

    let custom_formats: Vec<monarr_scoring::CustomFormat> = cfs_res
        .ok()
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default()
        .iter()
        .filter_map(|row| {
            monarr_scoring::CustomFormat::from_canonical_or_arr_json(row, kind)
                .ok()
                .map(|ccf| ccf.format)
        })
        .collect();

    let tag_domain = if kind == MediaKind::Movie {
        crate::arr_compat::ArrCompatDomain::Radarr
    } else {
        crate::arr_compat::ArrCompatDomain::Sonarr
    };
    let tag_labels = crate::arr_compat::tag_labels_by_id(&st, tag_domain)
        .await
        .unwrap_or_default();
    let release_profiles: Vec<monarr_scoring::ReleaseProfile> = rps_res
        .ok()
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default()
        .iter()
        .filter_map(|row| crate::arr_compat::release_profile_from_row(row, kind, &tag_labels).ok())
        .collect();

    let delay_profiles: Vec<monarr_scoring::DelayProfile> = dps_res
        .ok()
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default()
        .iter()
        .filter_map(|row| crate::arr_compat::delay_profile_from_row(row, kind, &tag_labels).ok())
        .collect();
    let explain_tags: Vec<String> = p
        .tags
        .as_deref()
        .map(|raw| {
            raw.split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let delay_profile: monarr_scoring::DelayProfile =
        monarr_scoring::DelayProfile::best_for_tags(&delay_profiles, &explain_tags).clone();

    let original_language = p
        .original_language
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(monarr_scoring::Language::from_name)
        .filter(|l| *l != monarr_scoring::Language::Unknown);
    let detected_catalog_fmt =
        if let Some(explicit) = p.format.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            explicit.to_ascii_lowercase()
        } else {
            let low = title.to_ascii_lowercase();
            let candidates: &[&str] = match kind {
                MediaKind::Music => &["flac", "alac", "wav", "mp3", "aac", "ogg", "opus", "dsd"],
                MediaKind::Book => &["epub", "azw3", "mobi", "pdf", "txt"],
                MediaKind::Audiobook => &["m4b", "mp3", "m4a", "flac", "opus"],
                MediaKind::Comic | MediaKind::Manga => &["cbz", "cbr", "cb7", "pdf"],
                _ => &[],
            };
            candidates
                .iter()
                .find(|tok| {
                    low.split(|c: char| !c.is_ascii_alphanumeric())
                        .any(|word| word == **tok)
                })
                .map(|s| (*s).to_string())
                .unwrap_or_default()
        };
    let catalog_format_allowed = match kind {
        MediaKind::Movie | MediaKind::Tv => true,
        _ => {
            !detected_catalog_fmt.is_empty()
                && (profile.items.is_empty()
                    || profile_ident.eq_ignore_ascii_case("default")
                    || profile
                        .name
                        .to_ascii_lowercase()
                        .contains(&detected_catalog_fmt)
                    || profile.items.iter().any(|it| {
                        it.allowed
                            && (it.name.as_deref().is_some_and(|n| {
                                n.to_ascii_lowercase().contains(&detected_catalog_fmt)
                            }) || it.quality.is_some_and(|q| {
                                q.title()
                                    .to_ascii_lowercase()
                                    .contains(&detected_catalog_fmt)
                            }))
                    }))
        }
    };
    let explain_protocol = p
        .protocol
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_else(|| "torrent".to_string());
    let domain = match kind {
        MediaKind::Movie => monarr_scoring::DomainDecisionContext::Movie {
            parsed: &mv_parsed,
            runtime_mins: 120,
            movie_is_available: true,
            availability_label: "released",
            allow_hardcoded_subs: false,
            whitelisted_hardcoded_subs: Vec::new(),
            original_language,
        },
        MediaKind::Tv => monarr_scoring::DomainDecisionContext::Tv {
            parsed: &ep_parsed,
            is_anime: p.is_anime.unwrap_or(false),
            episode_runtimes_mins: vec![45],
            episode_air_dates: Vec::new(),
            allow_multi_season: true,
            allow_split_episode: true,
            season_pack_only: false,
            original_language,
        },
        other => monarr_scoring::DomainDecisionContext::Catalog {
            kind: other,
            target_revision: "explain",
            format: &detected_catalog_fmt,
            format_allowed: catalog_format_allowed,
            title_matched: true,
            original_language,
        },
    };

    let eval_input = monarr_scoring::DecisionEvaluationInput {
        release_title: title.to_string(),
        protocol: explain_protocol.clone(),
        size_bytes: p.size_bytes.unwrap_or(0),
        seeders: Some(10),
        peers: Some(10),
        min_seeders: 1,
        age_minutes: 0.0,
        indexer_id: "explain".to_string(),
        indexer_priority: 25,
        indexer_flags: monarr_scoring::IndexerFlags::default(),
        blocklisted: false,
        user_invoked_search: true,
        proper_preference: monarr_scoring::ProperDownloadTypes::PreferAndUpgrade,
        rules: monarr_scoring::DecisionRules::new(
            &profile,
            &custom_formats,
            &delay_profile,
            &release_profiles,
        ),
        item_tags: &explain_tags,
        existing_disk: Vec::new(),
        existing_queue: Vec::new(),
        domain,
    };
    let decision = monarr_scoring::evaluate_download_decision(&eval_input);
    let explanation =
        monarr_scoring::score_explanation_from_decision_with_profile(&decision, &profile, title);
    let mut base = serde_json::to_value(&explanation).unwrap_or_default();
    if let Some(obj) = base.as_object_mut() {
        obj.insert(
            "sonarr_parse".into(),
            serde_json::to_value(&ep_parsed).unwrap_or_default(),
        );
        obj.insert(
            "radarr_parse".into(),
            serde_json::to_value(&mv_parsed).unwrap_or_default(),
        );
        obj.insert(
            "decision".into(),
            serde_json::to_value(&decision).unwrap_or_default(),
        );
        obj.insert(
            "simulation".into(),
            json!({
                "kind": kind.as_str(),
                "profile": profile.name,
                "source": profile_source,
                "protocol": explain_protocol,
                "format": if detected_catalog_fmt.is_empty() { Value::Null } else { json!(detected_catalog_fmt) },
                "is_anime": p.is_anime.unwrap_or(false),
                "runtime_minutes": match kind {
                    MediaKind::Movie => json!(120),
                    MediaKind::Tv => json!(45),
                    _ => Value::Null,
                },
                "size_bytes": p.size_bytes,
                "seeders": 10,
                "peers": 10
            }),
        );
        obj.insert("canonical".into(), json!(true));
    }
    Json(base).into_response()
}

pub(crate) async fn api_tv_detail(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    catalog_json_control_result(st.control.tv_series_detail(&id).await)
}

pub(crate) async fn api_tv_monitor(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<TvMonitorBody>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let res = st
        .control
        .tv_apply_monitoring(&id, &body.monitor_type)
        .await;
    if res.is_ok() {
        cache.invalidate_library_and_wanted().await;
    }
    json_control_result(res)
}

pub(crate) async fn api_library_node_monitor(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath((id, node_id)): AxumPath<(String, String)>,
    Json(body): Json<NodeMonitorBody>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let res = st
        .control
        .library_node_monitor(&id, &node_id, body.monitored)
        .await;
    if res.is_ok() {
        cache.invalidate_library_and_wanted().await;
    }
    json_control_result(res)
}

pub(crate) async fn api_movie_detail(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    catalog_json_control_result(st.control.movie_detail(&id).await)
}

pub(crate) async fn api_movie_update(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let Some(obj) = body.as_object() else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "movie update body must be a JSON object",
        );
    };
    let mut patch = serde_json::Map::new();
    let monitored = obj.get("monitored").and_then(Value::as_bool);
    if let Some(m) = monitored {
        patch.insert("monitored".to_string(), json!(m));
    }
    if let Some(qp_str) = obj
        .get("quality_profile")
        .or_else(|| obj.get("qualityProfile"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        patch.insert("quality_profile".to_string(), json!(qp_str));
    }
    let qp_id_val = obj
        .get("quality_profile_id")
        .or_else(|| obj.get("qualityProfileId"))
        .filter(|v| !v.is_null())
        .cloned();
    let qp_i64 = qp_id_val.as_ref().and_then(|v| {
        v.as_i64()
            .or_else(|| v.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
    });
    if let Some(qp_val) = qp_id_val {
        patch.insert("quality_profile_id".to_string(), qp_val);
    }
    for (snake, camel, alt) in [
        ("minimum_availability", "minimumAvailability", None),
        ("availability_delay_days", "availabilityDelayDays", None),
        ("root_path", "rootPath", Some("path")),
        ("move_files", "moveFiles", None),
        ("allow_hardcoded_subs", "allowHardcodedSubs", None),
        (
            "whitelisted_hardcoded_subs",
            "whitelistedHardcodedSubs",
            None,
        ),
        ("edition", "edition", None),
        ("release_group", "releaseGroup", None),
        ("certification", "certification", None),
        ("runtime_mins", "runtimeMins", None),
        ("in_cinemas", "inCinemas", None),
        ("digital_release", "digitalRelease", None),
        ("physical_release", "physicalRelease", None),
        ("collection_tmdb_id", "collectionTmdbId", None),
    ] {
        if let Some(v) = obj
            .get(snake)
            .or_else(|| obj.get(camel))
            .or_else(|| alt.and_then(|k| obj.get(k)))
            .filter(|v| !v.is_null())
        {
            patch.insert(snake.to_string(), v.clone());
        }
    }
    if let Some(tags_arr) = obj.get("tags").and_then(Value::as_array) {
        let tags: Vec<String> = tags_arr
            .iter()
            .filter_map(|v| {
                v.as_str()
                    .map(ToOwned::to_owned)
                    .or_else(|| v.as_u64().map(|n| n.to_string()))
                    .or_else(|| v.as_i64().map(|n| n.to_string()))
            })
            .collect();
        patch.insert("tags".to_string(), json!(tags));
    }
    if patch.is_empty() {
        return json_err(
            StatusCode::BAD_REQUEST,
            "at least one movie update field is required",
        );
    }
    let res = match st
        .control
        .movie_update_patch(&id, Value::Object(patch))
        .await
    {
        Err(e) if e.is_module_unavailable() => {
            st.control.movie_update(&id, monitored, qp_i64).await
        }
        other => other,
    };
    if res.is_ok() {
        cache.invalidate_library_and_wanted().await;
    }
    json_control_result(res)
}

pub(crate) async fn api_movies_collections(
    State(st): State<WebAppState>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.movie_collections_list().await)
}

pub(crate) async fn api_movies_rss_sync(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<TvRssSyncQuery>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let res = st.control.movie_rss_sync(q.dry_run).await;
    if res.is_ok() && q.dry_run != Some(true) {
        cache.invalidate_library_and_wanted().await;
    }
    json_control_result(res)
}

pub(crate) async fn api_movies_refresh_metadata(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<TvRefreshQuery>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let res = st
        .control
        .movie_refresh_metadata(q.item_id.as_deref())
        .await;
    if res.is_ok() {
        cache.invalidate_library_and_wanted().await;
    }
    json_control_result(res)
}

pub(crate) async fn api_movies_collection_update(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let monitored = body
        .get("monitored")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let res = match st.control.update_movie_collection(&id, body).await {
        Err(e) if e.is_module_unavailable() => {
            st.control.movie_collection_update(&id, monitored).await
        }
        other => other,
    };
    if res.is_ok() {
        cache.invalidate_library_and_wanted().await;
    }
    json_control_result(res)
}

pub(crate) async fn api_movies_collection_delete(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let res = st.control.movie_collection_delete(&id).await;
    if res.is_ok() {
        cache.invalidate_library_and_wanted().await;
    }
    json_control_result(res)
}

pub(crate) async fn api_movies_exclusions_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.movie_exclusions_list().await)
}

pub(crate) async fn api_movies_exclusion_add(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.movie_exclusion_add(body).await)
}

pub(crate) async fn api_movies_exclusion_delete(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.movie_exclusion_delete(&id).await)
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct NativeManualImportQuery {
    folder: Option<String>,
    kind: Option<String>,
}

pub(crate) async fn api_manual_import_preview(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    q_res: std::result::Result<
        Query<NativeManualImportQuery>,
        axum::extract::rejection::QueryRejection,
    >,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let Query(q) = match q_res {
        Ok(q) => q,
        Err(_) => return json_err(StatusCode::BAD_REQUEST, "invalid query parameters"),
    };
    let Some(raw_folder) = q.folder.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "missing required query parameter 'folder'",
        );
    };
    let clean_folder = match crate::arr_compat::validate_canonical_abs_path(raw_folder, "folder") {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let kind = match parse_optional_media_kind(q.kind.as_deref()) {
        Ok(k) => k,
        Err(resp) => return resp,
    };
    json_control_result(st.control.manual_import_preview(&clean_folder, kind).await)
}

pub(crate) async fn api_manual_import_execute(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let items_to_check: Vec<&Value> = if let Some(arr) = body.as_array() {
        arr.iter().collect()
    } else if let Some(arr) = body
        .get("items")
        .or_else(|| body.get("files"))
        .and_then(Value::as_array)
    {
        arr.iter().collect()
    } else {
        vec![&body]
    };
    for item in items_to_check {
        for key in ["path", "folder", "folderName"] {
            if let Some(raw) = item
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if let Err(resp) = crate::arr_compat::validate_canonical_abs_path(raw, key) {
                    return resp;
                }
            }
        }
    }
    let res = st.control.manual_import_execute(body).await;
    if res.is_ok() {
        cache.invalidate_library_and_wanted().await;
    }
    json_control_result(res)
}

pub(crate) async fn api_library_interactive_search(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    body: axum::body::Bytes,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let req = match parse_optional_json_body(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    json_control_result(st.control.interactive_search(&id, req).await)
}

async fn serve_wanted_cached<FCached, FutCached, FDirect, FutDirect>(
    st: &WebAppState,
    cache: &WebReadCache,
    full_key: &str,
    cacheable: bool,
    params: &WantedParams,
    fetch_cached: FCached,
    fetch_direct: FDirect,
) -> Response
where
    FCached: FnOnce() -> FutCached,
    FutCached: std::future::Future<Output = Result<Arc<Value>>>,
    FDirect: FnOnce() -> FutDirect,
    FutDirect: std::future::Future<Output = Result<Value>>,
{
    if let Err(e) = cache.sync_catalog(st).await {
        return monarr_err_response(&e);
    }
    let q_str = params
        .q
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);
    let has_paging = params.offset.is_some() || params.limit.is_some() || q_str.is_some();
    if !has_paging {
        return match cache
            .get_wanted_full_json(full_key, cacheable, fetch_direct)
            .await
        {
            Ok(bytes) => bytes_json_response((*bytes).clone()),
            Err(e) => monarr_err_response(&e),
        };
    }
    match fetch_cached().await {
        Ok(val) => paginate_wanted_value(&val, params, q_str.as_deref()),
        Err(e) => monarr_err_response(&e),
    }
}

fn paginate_wanted_value(val: &Value, params: &WantedParams, q_str: Option<&str>) -> Response {
    let Some(items) = val.get("items").and_then(Value::as_array) else {
        return Json(val).into_response();
    };
    let filtered: Vec<&Value> = items
        .iter()
        .filter(|item| {
            let Some(q) = q_str else {
                return true;
            };
            [
                "title",
                "series_title",
                "episode_title",
                "quality_profile",
                "current_quality",
                "availability_state",
                "availability_label",
            ]
            .iter()
            .any(|field| {
                item.get(*field)
                    .and_then(Value::as_str)
                    .is_some_and(|s| s.to_ascii_lowercase().contains(q))
            })
        })
        .collect();
    let total = filtered.len();
    let offset = params.offset.unwrap_or(0).min(total);
    let limit = params.limit.unwrap_or(50).clamp(1, 500);
    let page: Vec<Value> = filtered
        .into_iter()
        .skip(offset)
        .take(limit)
        .cloned()
        .collect();
    let mut out = json!({
        "total": total,
        "count": page.len(),
        "offset": offset,
        "limit": limit,
        "items": page,
    });
    if let Some(sc) = val.get("stage_counts") {
        if let Some(obj) = out.as_object_mut() {
            obj.insert("stage_counts".into(), sc.clone());
        }
    }
    Json(out).into_response()
}

pub(crate) async fn api_wanted_missing(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<WantedParams>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let kind = match parse_optional_media_kind(q.kind.as_deref()) {
        Ok(k) => k,
        Err(resp) => return resp,
    };
    let full_key = format!("missing:{}", media_kind_cache_key(kind));
    serve_wanted_cached(
        &st,
        &cache,
        &full_key,
        true,
        &q,
        || cache.get_wanted_missing(&st, kind),
        || st.control.wanted_missing(kind),
    )
    .await
}

pub(crate) async fn api_wanted_unreleased(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<WantedParams>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let kind = match parse_optional_media_kind(q.kind.as_deref()) {
        Ok(k) => k,
        Err(resp) => return resp,
    };
    let cacheable = is_cacheable_unreleased_stage(q.stage.as_deref());
    let full_key = format!(
        "unreleased:{}:{}",
        media_kind_cache_key(kind),
        q.stage.as_deref().unwrap_or("").trim()
    );
    serve_wanted_cached(
        &st,
        &cache,
        &full_key,
        cacheable,
        &q,
        || cache.get_wanted_unreleased(&st, kind, q.stage.as_deref()),
        || st.control.wanted_unreleased(kind, q.stage.as_deref()),
    )
    .await
}

pub(crate) async fn api_wanted_cutoff(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<WantedParams>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let kind = match parse_optional_media_kind(q.kind.as_deref()) {
        Ok(k) => k,
        Err(resp) => return resp,
    };
    let full_key = format!("cutoff:{}", media_kind_cache_key(kind));
    serve_wanted_cached(
        &st,
        &cache,
        &full_key,
        true,
        &q,
        || cache.get_wanted_cutoff(&st, kind),
        || st.control.wanted_cutoff(kind),
    )
    .await
}

fn deserialize_non_null_opt_string<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    String::deserialize(deserializer).map(Some)
}

fn is_valid_selection_revision(rev: &str) -> bool {
    rev.len() == 64 && rev.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WantedSearchBody {
    kind: String,
    limit: Option<usize>,
    preview_only: Option<bool>,
    after: Option<String>,
    #[serde(default, deserialize_with = "deserialize_non_null_opt_string")]
    expected_selection_revision: Option<String>,
}

async fn handle_wanted_search(
    st: WebAppState,
    cache: Arc<WebReadCache>,
    principal: Option<auth::AuthPrincipal>,
    headers: HeaderMap,
    body: axum::body::Bytes,
    cutoff: bool,
) -> Response {
    if let Err(resp) = auth::require_admin(&st, &headers, principal.as_ref()) {
        return resp;
    }
    if body.iter().find(|c| !c.is_ascii_whitespace()) != Some(&b'{') {
        return json_err(StatusCode::BAD_REQUEST, "expected JSON object body");
    }
    let req: WantedSearchBody = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return json_err(StatusCode::BAD_REQUEST, format!("invalid JSON body: {e}")),
    };
    let kind = match req.kind.as_str() {
        "tv" => MediaKind::Tv,
        "movie" => MediaKind::Movie,
        _ => {
            return json_err(
                StatusCode::BAD_REQUEST,
                "invalid 'kind': expected 'tv' or 'movie'",
            );
        }
    };
    let limit = req.limit.unwrap_or(5);
    if !(1..=25).contains(&limit) {
        return json_err(
            StatusCode::BAD_REQUEST,
            "invalid 'limit': must be between 1 and 25",
        );
    }
    let preview_only = req.preview_only.unwrap_or(true);
    if let Some(ref after) = req.after {
        if after.is_empty()
            || after.len() > 512
            || after.trim() != after
            || after.chars().any(|c| c == '\0' || c.is_control())
        {
            return json_err(
                StatusCode::BAD_REQUEST,
                "invalid 'after': must be non-empty, <= 512 bytes, without leading/trailing whitespace or control characters",
            );
        }
    }
    match (preview_only, req.expected_selection_revision.as_deref()) {
        (true, Some(_)) => {
            return json_err(
                StatusCode::BAD_REQUEST,
                "invalid 'expected_selection_revision': only allowed when preview_only is false",
            );
        }
        (false, None) => {
            return json_err(
                StatusCode::BAD_REQUEST,
                "missing 'expected_selection_revision': required when preview_only is false",
            );
        }
        (false, Some(rev)) if !is_valid_selection_revision(rev) => {
            return json_err(
                StatusCode::BAD_REQUEST,
                "invalid 'expected_selection_revision': must be 64 lowercase hex characters",
            );
        }
        _ => {}
    }
    let res = st
        .control
        .wanted_search_with_selection(
            kind,
            cutoff,
            limit,
            preview_only,
            req.after,
            req.expected_selection_revision,
        )
        .await;
    if res.is_ok() && !preview_only {
        cache.invalidate_transfers().await;
        cache.invalidate_library_and_wanted().await;
    }
    match res {
        Err(ref e @ monarr_core::MonarrError::Policy(ref msg))
            if msg == "wanted selection changed" =>
        {
            json_err(StatusCode::CONFLICT, e.to_string())
        }
        other => json_control_result(other),
    }
}

pub(crate) async fn api_wanted_missing_search(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    maybe_principal: Option<Extension<Option<auth::AuthPrincipal>>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let principal = maybe_principal.and_then(|Extension(p)| p);
    handle_wanted_search(st, cache, principal, headers, body, false).await
}

pub(crate) async fn api_wanted_cutoff_search(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    maybe_principal: Option<Extension<Option<auth::AuthPrincipal>>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let principal = maybe_principal.and_then(|Extension(p)| p);
    handle_wanted_search(st, cache, principal, headers, body, true).await
}

pub(crate) async fn api_activity_queue(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match cache.get_activity_queue_json(&st).await {
        Ok(bytes) => bytes_json_response((*bytes).clone()),
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_activity_history(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<HistoryParams>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    if let (Some(offset), None) = (q.offset, &q.item_id) {
        return json_control_result(
            st.control
                .activity_records(
                    false,
                    offset,
                    q.q.as_deref().unwrap_or_default(),
                    q.indexer.as_deref().unwrap_or_default(),
                )
                .await,
        );
    }
    let limit = q.limit.unwrap_or(50).clamp(1, 500);
    json_control_result(
        st.control
            .activity_history(q.item_id.as_deref(), limit)
            .await,
    )
}

pub(crate) async fn api_activity_blocklist(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<BlocklistParams>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    if let (Some(offset), None) = (q.offset, &q.item_id) {
        return json_control_result(
            st.control
                .activity_records(
                    true,
                    offset,
                    q.q.as_deref().unwrap_or_default(),
                    q.indexer.as_deref().unwrap_or_default(),
                )
                .await,
        );
    }
    json_control_result(st.control.blocklist_list(q.item_id.as_deref()).await)
}

pub(crate) async fn api_activity_blocklist_delete(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.blocklist_remove(&id).await)
}

pub(crate) async fn api_library_rename_preview(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    catalog_json_control_result(st.control.rename_preview(&id).await)
}

pub(crate) async fn api_library_rename_apply(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    body: axum::body::Bytes,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let dry_run = if body.is_empty() {
        true
    } else {
        match serde_json::from_slice::<RenameApplyBody>(&body) {
            Ok(b) => b.dry_run.unwrap_or(true),
            Err(e) => return json_err(StatusCode::BAD_REQUEST, format!("invalid JSON: {e}")),
        }
    };
    let res = st.control.rename_apply(&id, dry_run).await;
    if res.is_ok() && !dry_run {
        cache.invalidate_library_and_wanted().await;
    }
    json_control_result(res)
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct TvRssSyncQuery {
    dry_run: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct TvRefreshQuery {
    item_id: Option<String>,
}

pub(crate) async fn api_tv_rss_sync(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<TvRssSyncQuery>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let res = st.control.tv_rss_sync(q.dry_run).await;
    if res.is_ok() && q.dry_run != Some(true) {
        cache.invalidate_library_and_wanted().await;
    }
    json_control_result(res)
}

pub(crate) async fn api_tv_refresh_metadata(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<TvRefreshQuery>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let res = st.control.tv_refresh_metadata(q.item_id.as_deref()).await;
    if res.is_ok() {
        cache.invalidate_library_and_wanted().await;
    }
    json_control_result(res)
}

pub(crate) async fn api_profiles_quality_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<KindQueryParams>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let kind = match parse_optional_media_kind(q.kind.as_deref()) {
        Ok(k) => k,
        Err(resp) => return resp,
    };
    json_control_result(st.control.quality_profiles_list(kind).await)
}

pub(crate) async fn api_profiles_quality_upsert(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.quality_profile_upsert(body).await {
        Err(monarr_core::MonarrError::Policy(message))
            if message == monarr_scoring::trash_sync::QUALITY_PROFILE_CONFLICT =>
        {
            json_err(StatusCode::CONFLICT, message)
        }
        result => json_control_result(result),
    }
}

pub(crate) async fn api_profiles_quality_definitions_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<KindQueryParams>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let kind = match parse_optional_media_kind(q.kind.as_deref()) {
        Ok(k) => k,
        Err(resp) => return resp,
    };
    json_control_result(st.control.quality_definitions_list(kind).await)
}

pub(crate) async fn api_profiles_quality_definitions_upsert(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.quality_definition_upsert(body).await)
}

pub(crate) async fn api_profiles_cf_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<KindQueryParams>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let kind = match parse_optional_media_kind(q.kind.as_deref()) {
        Ok(k) => k,
        Err(resp) => return resp,
    };
    json_control_result(st.control.custom_formats_list(kind).await)
}

pub(crate) async fn api_profiles_cf_upsert(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.custom_format_upsert(body).await)
}

pub(crate) async fn api_profiles_delay_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<KindQueryParams>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let kind = match parse_optional_media_kind(q.kind.as_deref()) {
        Ok(k) => k,
        Err(resp) => return resp,
    };
    json_control_result(st.control.delay_profiles_list(kind).await)
}

pub(crate) async fn api_profiles_release_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<KindQueryParams>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let kind = match parse_optional_media_kind(q.kind.as_deref()) {
        Ok(k) => k,
        Err(resp) => return resp,
    };
    json_control_result(st.control.release_profiles_list(kind).await)
}

pub(crate) async fn api_naming_get(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(kind_str): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let Some(kind) = MediaKind::parse(&kind_str).filter(|k| !k.is_restricted()) else {
        return json_err(
            StatusCode::BAD_REQUEST,
            format!("unknown media kind '{kind_str}'"),
        );
    };
    json_control_result(st.control.naming_config_get(kind).await)
}

pub(crate) async fn api_naming_set(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(kind_str): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let Some(kind) = MediaKind::parse(&kind_str).filter(|k| !k.is_restricted()) else {
        return json_err(
            StatusCode::BAD_REQUEST,
            format!("unknown media kind '{kind_str}'"),
        );
    };
    json_control_result(st.control.naming_config_set(kind, body).await)
}

#[derive(Debug, Deserialize)]
pub(crate) struct PlexPinCheckQuery {
    apply: Option<bool>,
    server_url: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ArtworkQuery {
    kind: Option<String>,
    season: Option<i32>,
    source: Option<String>,
    exp: Option<i64>,
    sig: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct MetadataLookupQuery {
    kind: Option<String>,
    q: Option<String>,
    year: Option<i32>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ArtworkCandidatesQuery {
    kind: Option<String>,
}

pub(crate) async fn api_plex_status(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.plex_status().await)
}

pub(crate) async fn api_plex_sessions(
    State(st): State<WebAppState>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.plex_sessions().await)
}

pub(crate) async fn api_plex_drift(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match cache.get_plex_drift_json(&st).await {
        Ok(bytes) => bytes_json_response((*bytes).clone()),
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_plex_sync(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let res = st.control.plex_sync().await;
    if res.is_ok() {
        cache.invalidate_library_and_wanted().await;
    }
    json_control_result(res)
}

pub(crate) async fn api_plex_scan(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    body: Option<Json<Value>>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let payload = body.map(|Json(v)| v).unwrap_or_else(|| json!({}));
    let res = st.control.plex_scan(payload).await;
    if res.is_ok() {
        cache.invalidate_plex_drift().await;
    }
    json_control_result(res)
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct PlexMatchesQuery {
    title: Option<String>,
    year: Option<u16>,
    agent: Option<String>,
}

pub(crate) async fn api_plex_item_matches(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(rating_key): AxumPath<String>,
    Query(q): Query<PlexMatchesQuery>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(
        st.control
            .plex_item_matches(&rating_key, q.title.as_deref(), q.year, q.agent.as_deref())
            .await,
    )
}

pub(crate) async fn api_plex_item_match_apply(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(rating_key): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let res = st.control.plex_item_match_apply(&rating_key, body).await;
    if res.is_ok() {
        cache.invalidate_library_and_wanted().await;
    }
    json_control_result(res)
}

pub(crate) async fn api_plex_item_refresh(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(rating_key): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let res = st.control.plex_item_refresh(&rating_key).await;
    if res.is_ok() {
        cache.invalidate_plex_drift().await;
    }
    json_control_result(res)
}

pub(crate) async fn api_plex_drift_link(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let res = st.control.plex_drift_link(body).await;
    if res.is_ok() {
        cache.invalidate_library_and_wanted().await;
    }
    json_control_result(res)
}

pub(crate) async fn api_plex_drift_ignore(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let res = st.control.plex_drift_ignore(body).await;
    if res.is_ok() {
        cache.invalidate_plex_drift().await;
    }
    json_control_result(res)
}

pub(crate) async fn api_plex_section_empty_trash(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(section_key): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let res = st.control.plex_section_empty_trash(&section_key).await;
    if res.is_ok() {
        cache.invalidate_plex_drift().await;
    }
    json_control_result(res)
}

pub(crate) async fn api_plex_test(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.plex_test(body).await)
}

pub(crate) async fn api_plex_auth_pin_create(
    State(st): State<WebAppState>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.plex_auth_pin_create().await)
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct PlexPinApplyBody {
    server_url: Option<String>,
}

pub(crate) async fn api_plex_auth_pin_check(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<PlexPinCheckQuery>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    if q.apply.unwrap_or(false) {
        return (
            StatusCode::METHOD_NOT_ALLOWED,
            [(header::ALLOW, "POST")],
            Json(json!({
                "error": "PIN apply is not allowed on GET; use POST /api/v1/plex/auth/pin/{id}/apply"
            })),
        )
            .into_response();
    }
    json_control_result(
        st.control
            .plex_auth_pin_check(id, false, q.server_url)
            .await,
    )
}

pub(crate) async fn api_plex_auth_pin_apply(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    body: axum::body::Bytes,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let parsed: PlexPinApplyBody = if body.iter().all(|b| b.is_ascii_whitespace()) {
        PlexPinApplyBody::default()
    } else {
        match serde_json::from_slice(&body) {
            Ok(v) => v,
            Err(e) => return json_err(StatusCode::BAD_REQUEST, format!("invalid JSON body: {e}")),
        }
    };
    let server_url = match parsed
        .server_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => {
            let Ok(u) = url::Url::parse(raw) else {
                return json_err(StatusCode::BAD_REQUEST, "invalid plex server_url");
            };
            if !matches!(u.scheme(), "http" | "https")
                || !u.username().is_empty()
                || u.password().is_some()
                || u.query().is_some()
                || u.fragment().is_some()
            {
                return json_err(
                    StatusCode::BAD_REQUEST,
                    "server_url must be http(s) without credentials, query, or fragment",
                );
            }
            Some(raw.to_string())
        }
        None => None,
    };
    json_control_result(st.control.plex_auth_pin_check(id, true, server_url).await)
}

pub(crate) async fn api_plex_artwork_signed(
    State(st): State<WebAppState>,
    AxumPath(item_id): AxumPath<String>,
    q_res: std::result::Result<Query<ArtworkQuery>, axum::extract::rejection::QueryRejection>,
) -> Response {
    let Query(q) = match q_res {
        Ok(q) => q,
        Err(_) => {
            return json_err(
                StatusCode::BAD_REQUEST,
                "missing or invalid 'exp' and 'sig' query parameters",
            )
        }
    };
    let (Some(exp), Some(sig)) = (
        q.exp,
        q.sig.as_deref().map(str::trim).filter(|s| !s.is_empty()),
    ) else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "missing required 'exp' and 'sig' query parameters",
        );
    };
    let kind = q.kind.as_deref().unwrap_or("poster");
    let season = q.season.unwrap_or(-1);
    match st
        .control
        .artwork_signed(&item_id, kind, season, q.source.as_deref(), exp, sig)
        .await
    {
        Ok((bytes, ct)) => (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, ct),
                (
                    header::HeaderName::from_static("x-content-type-options"),
                    "nosniff".to_string(),
                ),
                (header::CACHE_CONTROL, "private, max-age=86400".to_string()),
            ],
            bytes,
        )
            .into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_metadata_status(
    State(st): State<WebAppState>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.metadata_status().await)
}

pub(crate) async fn api_metadata_lookup(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    q_res: std::result::Result<
        Query<MetadataLookupQuery>,
        axum::extract::rejection::QueryRejection,
    >,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let Query(q) = match q_res {
        Ok(q) => q,
        Err(_) => return json_err(StatusCode::BAD_REQUEST, "invalid query parameters"),
    };
    let Some(query) = q.q.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "missing required query parameter 'q'",
        );
    };
    let kind = q.kind.as_deref().unwrap_or("tv");
    json_control_result(st.control.metadata_lookup(kind, query, q.year).await)
}

pub(crate) async fn api_metadata_refresh(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let payload = match parse_optional_json_body(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let res = st.control.metadata_refresh(payload).await;
    if res.is_ok() {
        cache.invalidate_library_and_wanted().await;
    }
    json_control_result(res)
}

pub(crate) async fn api_artwork_candidates(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Query(q): Query<ArtworkCandidatesQuery>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let kind = q.kind.as_deref().unwrap_or("poster");
    catalog_json_control_result(st.control.artwork_candidates(&id, kind).await)
}

pub(crate) async fn api_artwork_pin(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let res = st.control.artwork_pin(&id, body).await;
    if res.is_ok() {
        cache.invalidate_library_and_wanted().await;
    }
    json_control_result(res)
}

fn project_playback_provenance(raw: &Value) -> Value {
    let mut item_out = serde_json::Map::new();
    if let Some(it) = raw.get("item").and_then(Value::as_object) {
        for key in ["id", "title", "kind", "year"] {
            if let Some(v) = it.get(key) {
                item_out.insert(key.to_string(), v.clone());
            }
        }
    }
    let files_out: Vec<Value> = raw
        .get("files")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|f| {
                    let mid = f
                        .get("media_file_id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())?;
                    let raw_path = f.get("path").and_then(Value::as_str).unwrap_or(mid);
                    let basename = raw_path
                        .rsplit(['/', '\\'])
                        .find(|seg| !seg.is_empty())
                        .unwrap_or(mid);
                    Some(json!({
                        "media_file_id": mid,
                        "path": basename,
                    }))
                })
                .collect()
        })
        .unwrap_or_default();
    json!({
        "item": Value::Object(item_out),
        "files": files_out,
    })
}

pub(crate) async fn api_library_provenance(
    State(st): State<WebAppState>,
    principal_ext: Option<axum::extract::Extension<Option<crate::auth::AuthPrincipal>>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    let principal = principal_ext.and_then(|axum::extract::Extension(p)| p);
    let is_admin = check_auth(&st.cfg, &headers) || principal.as_ref().is_some_and(|p| p.is_admin);
    if is_admin {
        return catalog_json_control_result(st.control.library_item_provenance(&id).await);
    }
    if principal
        .as_ref()
        .is_some_and(crate::auth::AuthPrincipal::allows_media_playback)
    {
        return match st.control.library_item_provenance(&id).await {
            Ok(v) => crate::auth::with_no_store_private(
                Json(project_playback_provenance(&v)).into_response(),
            ),
            Err(e) => catalog_err_response(&e),
        };
    }
    if principal.is_some() {
        json_err(
            StatusCode::FORBIDDEN,
            "forbidden: playback permission required",
        )
    } else {
        json_err(StatusCode::UNAUTHORIZED, "unauthorized")
    }
}

pub(crate) async fn api_library_search(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    body: axum::body::Bytes,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let payload = match parse_optional_json_body(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let profile = payload.get("profile").and_then(|v| v.as_str());
    match st.control.library_item_search(&id, profile).await {
        Ok(mut v) => {
            cache_and_redact_search_urls(&mut v);
            sanitize_unsigned_artwork_urls(&mut v);
            Json(v).into_response()
        }
        Err(e) => catalog_err_response(&e),
    }
}

pub(crate) async fn api_library_grab(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Json(mut body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    resolve_cached_search_url(&mut body);
    match st.control.library_item_grab(&id, body).await {
        Ok(v) => {
            cache.invalidate_transfers().await;
            cache.invalidate_library_and_wanted().await;
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_library_nodes(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.library_item_nodes(&id).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_library_node_add(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.add_library_node(&id, body).await {
        Ok(v) => {
            cache.invalidate_library_and_wanted().await;
            (StatusCode::CREATED, Json(v)).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_library_external_id_add(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.add_external_id(&id, body).await {
        Ok(v) => {
            cache.invalidate_library_and_wanted().await;
            (StatusCode::CREATED, Json(v)).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_hunt_run(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    _body: axum::body::Bytes,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let mut resp_headers = HeaderMap::new();
    resp_headers.insert(
        header::HeaderName::from_static("deprecation"),
        header::HeaderValue::from_static("true"),
    );
    (
        StatusCode::GONE,
        resp_headers,
        Json(json!({
            "error": "The legacy backlog hunter module has been retired; use /api/v1/tv/rss-sync or /api/v1/movies/rss-sync instead.",
            "code": "endpoint_gone",
            "deprecated": true,
            "replacement": ["/api/v1/tv/rss-sync", "/api/v1/movies/rss-sync"]
        })),
    )
        .into_response()
}

pub(crate) async fn api_hygiene_evaluate(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let payload = match parse_optional_json_body(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let dry_run = payload
        .get("dry_run")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    match st.control.evaluate_queue_hygiene(dry_run).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_subtitles_scan(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let payload = match parse_optional_json_body(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let dry_run = payload
        .get("dry_run")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    match st.control.scan_subtitles(dry_run).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_transcode_plan(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let payload = match parse_optional_json_body(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let dry_run = payload.get("dry_run").and_then(|v| v.as_bool());
    match st.control.plan_transcode(dry_run).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_transcode_execute(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.execute_transcode_job(body).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_integrity_scan(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let payload = match parse_optional_json_body(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let limit = payload
        .get("limit")
        .and_then(|v| v.as_u64())
        .map(|v| v as usize);
    let time_budget_ms = payload.get("time_budget_ms").and_then(|v| v.as_u64());
    let detailed = payload
        .get("detailed")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let res = if detailed {
        let use_ffprobe = payload
            .get("use_ffprobe")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        let include_sha256 = payload
            .get("include_sha256")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        st.control
            .run_integrity_check_detailed(limit, time_budget_ms, use_ffprobe, include_sha256)
            .await
    } else {
        st.control
            .run_integrity_check_with_options(limit, time_budget_ms)
            .await
    };
    match res {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_collections(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.evaluate_collections().await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_collections_sync_plex(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let payload = match parse_optional_json_body(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let res = match st.control.kometa_sync_plex(payload.clone()).await {
        Err(e) if e.is_module_unavailable() => st.control.sync_collections_to_plex(payload).await,
        other => other,
    };
    json_control_result(res)
}

pub(crate) async fn api_policy_bundles(
    State(st): State<WebAppState>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.list_policy_bundles().await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) type PolicyReviewTokens = (Option<String>, Option<String>, Option<String>);

pub(crate) fn parse_policy_review_tokens(
    payload: &Value,
) -> std::result::Result<PolicyReviewTokens, Response> {
    let parse_pair =
        |primary: &str, alias: &str| -> std::result::Result<Option<String>, Response> {
            let mut parsed = [None, None];
            for (idx, key) in [primary, alias].into_iter().enumerate() {
                if let Some(raw) = payload.get(key) {
                    let Some(s) = raw.as_str().filter(|v| monarr_scoring::is_hex64(v)) else {
                        return Err(json_err(
                            StatusCode::BAD_REQUEST,
                            format!("invalid '{key}': expected 64-char lowercase hex token"),
                        ));
                    };
                    parsed[idx] = Some(s.to_string());
                }
            }
            match (&parsed[0], &parsed[1]) {
                (Some(a), Some(b)) if a != b => Err(json_err(
                    StatusCode::BAD_REQUEST,
                    format!("conflicting '{primary}' and '{alias}' review tokens"),
                )),
                _ => Ok(parsed[0].clone().or_else(|| parsed[1].clone())),
            }
        };
    let review_id = parse_pair("expected_review_id", "review_id")?;
    let preview_rev = parse_pair("expected_preview_revision", "local_preview_revision")?;
    let content_digest = parse_pair("expected_content_digest", "content_digest")?;
    Ok((review_id, preview_rev, content_digest))
}

pub(crate) async fn api_policy_sync(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let Some(bundle_id) = body.get("bundle_id").and_then(|v| v.as_str()) else {
        return json_err(StatusCode::BAD_REQUEST, "missing 'bundle_id'");
    };
    let dry_run = match body.get("dry_run") {
        Some(Value::Bool(b)) => *b,
        None => true,
        Some(_) => return json_err(StatusCode::BAD_REQUEST, "dry_run must be a boolean"),
    };
    let (review_id, preview_rev, content_digest) = match parse_policy_review_tokens(&body) {
        Ok(tokens) => tokens,
        Err(resp) => return resp,
    };
    if !dry_run && review_id.is_none() && preview_rev.is_none() {
        return json_err(
            StatusCode::BAD_REQUEST,
            "preview the policy before applying (review_id or local_preview_revision required)",
        );
    }
    match st
        .control
        .sync_policy_bundle_reviewed(
            bundle_id,
            Some(dry_run),
            review_id.as_deref(),
            preview_rev.as_deref(),
            content_digest.as_deref(),
        )
        .await
    {
        Ok(v) => {
            if !dry_run && v.get("applied").and_then(Value::as_bool) == Some(true) {
                cache.invalidate_arr_compat().await;
                cache.invalidate_library_and_wanted().await;
                cache.invalidate_status().await;
            }
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_requests_list(
    State(st): State<WebAppState>,
    maybe_principal: Option<Extension<Option<auth::AuthPrincipal>>>,
    headers: HeaderMap,
) -> Response {
    let principal = maybe_principal.and_then(|Extension(p)| p);
    if let Err(r) = auth::require_authenticated(&st, &headers, principal.as_ref()) {
        return r;
    }
    match st.control.list_requests().await {
        Ok(mut v) => {
            auth::scope_requests_feed_for_principal(&st, &mut v, principal.as_ref()).await;
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_requests_submit(
    State(st): State<WebAppState>,
    maybe_principal: Option<Extension<Option<auth::AuthPrincipal>>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let principal = maybe_principal.and_then(|Extension(p)| p);
    if let Err(r) = auth::require_authenticated(&st, &headers, principal.as_ref()) {
        return r;
    }
    auth::submit_request_normalized_with_headers(&st, principal.as_ref(), &headers, body).await
}

pub(crate) async fn api_request_approve(
    State(st): State<WebAppState>,
    Extension(principal): Extension<Option<auth::AuthPrincipal>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    body: axum::body::Bytes,
) -> Response {
    if let Err(r) = auth::require_admin_or_manager(&st, &headers, principal.as_ref()) {
        return r;
    }
    let opts = match parse_optional_json_body(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    auth::approve_request_normalized(&st, &id, opts, principal.as_ref()).await
}

pub(crate) async fn api_request_decline(
    State(st): State<WebAppState>,
    Extension(principal): Extension<Option<auth::AuthPrincipal>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    body: axum::body::Bytes,
) -> Response {
    if let Err(r) = auth::require_admin_or_manager(&st, &headers, principal.as_ref()) {
        return r;
    }
    auth::decline_request_normalized(&st, &id, body).await
}

pub(crate) async fn api_request_delete(
    State(st): State<WebAppState>,
    maybe_principal: Option<Extension<Option<auth::AuthPrincipal>>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    let principal = maybe_principal.and_then(|Extension(p)| p);
    if let Err(r) = auth::require_authenticated(&st, &headers, principal.as_ref()) {
        return r;
    }
    auth::delete_request_normalized(&st, principal.as_ref(), &id).await
}

pub(crate) async fn api_retention_evaluate(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let payload = match parse_optional_json_body(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let min_days = payload
        .get("min_unwatched_days")
        .and_then(|v| v.as_u64())
        .and_then(|v| u32::try_from(v).ok());
    let dry_run = payload.get("dry_run").and_then(|v| v.as_bool());
    match st.control.evaluate_retention(min_days, dry_run).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct RetentionQueueQuery {
    status: Option<String>,
}

pub(crate) async fn api_retention_rules_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.retention_rules_list().await)
}

pub(crate) async fn api_retention_rule_upsert(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.retention_rule_upsert(body).await)
}

pub(crate) async fn api_retention_rule_delete(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.retention_rule_delete(&id).await)
}

pub(crate) async fn api_retention_queue_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<RetentionQueueQuery>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.retention_queue_list(q.status.as_deref()).await)
}

pub(crate) async fn api_retention_queue_execute(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let payload = match parse_optional_json_body(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let dry_run = match payload.get("dry_run") {
        None | Some(Value::Null) => true,
        Some(v) => match v.as_bool() {
            Some(b) => b,
            None => return json_err(StatusCode::BAD_REQUEST, "'dry_run' must be a boolean"),
        },
    };
    let review_digest = match payload.get("review_digest") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        }
        Some(_) => {
            return json_err(StatusCode::BAD_REQUEST, "'review_digest' must be a string");
        }
    };
    let policy_digest = match payload.get("policy_digest") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        }
        Some(_) => {
            return json_err(StatusCode::BAD_REQUEST, "'policy_digest' must be a string");
        }
    };
    let principal = crate::handlers_transfers::derive_web_principal(&st.cfg, &headers);
    match st
        .control
        .retention_queue_execute_reviewed(
            Some(dry_run),
            &principal,
            review_digest.as_deref(),
            policy_digest.as_deref(),
        )
        .await
    {
        Ok(v) => Json(v).into_response(),
        Err(ref e) => crate::handlers_transfers::review_conflict_or_err(e),
    }
}

pub(crate) async fn api_retention_queue_restore(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(operation): AxumPath<String>,
    body: axum::body::Bytes,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    // Only the server-side receipt identifies the source and destination.
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Restore {
        dry_run: Option<bool>,
    }
    let preview = if body.is_empty() {
        true
    } else {
        // Serde also accepts a positional array for a struct. An explicitly
        // named dry_run field must be the only way to request a live restore.
        if body.iter().find(|c| !c.is_ascii_whitespace()) != Some(&b'{') {
            return json_err(StatusCode::BAD_REQUEST, "expected restore options object");
        }
        match serde_json::from_slice::<Restore>(&body) {
            Ok(options) => options.dry_run.unwrap_or(true),
            Err(_) => {
                return json_err(StatusCode::BAD_REQUEST, "expected optional dry_run boolean")
            }
        }
    };
    json_control_result(
        st.control
            .retention_queue_restore(&operation, Some(preview))
            .await,
    )
}

pub(crate) async fn api_tv_release_metrics(
    State(st): State<WebAppState>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.tv_release_metrics().await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use monarr_core::{config::WebConfig, EventBus, ModuleDescriptor, ModuleId, MonarrError};
    use monarr_kernel::ControlPlane;

    use std::sync::atomic::{AtomicUsize, Ordering as TestOrdering};

    #[derive(Default)]
    struct MusicGateMockControl {
        stamp: Option<Arc<AtomicUsize>>,
        reads: Arc<AtomicUsize>,
        quality_count: Arc<AtomicUsize>,
        art_count: Arc<AtomicUsize>,
        items: Vec<CatalogItem>,
        tv_enabled: bool,
        music_enabled: bool,
        books_enabled: bool,
        illustrated_enabled: bool,
    }

    #[async_trait]
    impl ControlPlane for MusicGateMockControl {
        async fn require_module_enabled(&self, id: ModuleId) -> Result<()> {
            let enabled = match id {
                ModuleId::MediaTv => self.tv_enabled,
                ModuleId::MediaMusic => self.music_enabled,
                ModuleId::MediaBooks => self.books_enabled,
                ModuleId::MediaIllustrated => self.illustrated_enabled,
                _ => true,
            };
            if enabled {
                Ok(())
            } else {
                Err(MonarrError::ModuleDisabled(id))
            }
        }

        async fn status_json(&self) -> Result<Value> {
            Ok(json!({}))
        }

        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            Vec::new()
        }

        async fn toggle_module(&self, _id: ModuleId, _enabled: bool) -> Result<ModuleDescriptor> {
            Err(MonarrError::Policy("not implemented".into()))
        }

        async fn get_redacted_config(&self) -> Result<Value> {
            Ok(json!({}))
        }

        async fn patch_config(&self, _patch: Value) -> Result<Value> {
            Ok(json!({}))
        }

        async fn library_window_artwork(&self, items: &[&CatalogItem]) -> Result<Value> {
            self.art_count.fetch_add(items.len(), TestOrdering::SeqCst);
            Ok(json!({}))
        }
        async fn library_window_quality(&self, ids: Vec<String>) -> Result<Value> {
            self.quality_count
                .fetch_add(ids.len(), TestOrdering::SeqCst);
            Ok(
                json!({"items": ids.iter().map(|id| json!({"item_id":id,"resolution":"720p","file_count":1})).collect::<Vec<_>>()}),
            )
        }
        async fn catalog_revision(&self) -> Result<Option<String>> {
            Ok(self
                .stamp
                .as_ref()
                .map(|s| s.load(TestOrdering::SeqCst).to_string()))
        }
        async fn library_cleanup(&self, _: &str, _: Option<Value>) -> Result<Value> {
            Ok(json!({"state": "running"}))
        }
        async fn list_library(&self, _kind: Option<MediaKind>) -> Result<Vec<CatalogItem>> {
            self.reads.fetch_add(1, TestOrdering::SeqCst);
            Ok(self.items.clone())
        }
    }

    #[tokio::test]
    async fn unchanged_cleanup_polls_reuse_library_and_first_reader_observes_background_changes() {
        let control = MusicGateMockControl {
            stamp: Some(Arc::default()),
            ..Default::default()
        };
        let stamp = control.stamp.clone().unwrap();
        let reads = control.reads.clone();
        let mut st = test_state(true, true);
        st.control = Arc::new(control);
        let cache = Arc::new(WebReadCache::new());
        let warm = cache.get_library_full_json(&st).await.unwrap();
        for _ in 0..30 {
            let response = api_library_cleanup_action(
                State(st.clone()),
                Extension(cache.clone()),
                HeaderMap::new(),
                Json(json!({"action":"status"})),
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK);
        }
        assert!(Arc::ptr_eq(
            &warm,
            &cache.get_library_full_json(&st).await.unwrap()
        ));
        assert_eq!(reads.load(TestOrdering::SeqCst), 1);
        // No browser remains open for the last poll.
        stamp.fetch_add(1, TestOrdering::SeqCst);
        let fresh = cache.get_library_full_json(&st).await.unwrap();
        assert!(!Arc::ptr_eq(&warm, &fresh));
        assert!(Arc::ptr_eq(
            &fresh,
            &cache.get_library_full_json(&st).await.unwrap()
        ));
        assert_eq!(reads.load(TestOrdering::SeqCst), 2);
    }

    #[tokio::test]
    async fn library_window_bounds_details_matches_old_ids_and_rejects_stale_selections() {
        use std::time::Instant;
        async fn payload(resp: Response) -> (Value, usize) {
            assert_eq!(resp.status(), StatusCode::OK);
            let bytes = axum::body::to_bytes(resp.into_body(), 64 * 1024 * 1024)
                .await
                .unwrap();
            (serde_json::from_slice(&bytes).unwrap(), bytes.len())
        }
        for n in [1_000, 10_000] {
            let now = chrono::Utc::now();
            let items = (0..=n)
                .rev()
                .map(|i| CatalogItem {
                    id: format!("id-{i:05}"),
                    kind: if i == n {
                        MediaKind::Adult
                    } else if i % 3 == 0 {
                        MediaKind::Tv
                    } else {
                        MediaKind::Movie
                    },
                    title: format!("Title {:05}", i / 2),
                    external_id: None,
                    year: Some(2022),
                    monitored: i % 4 == 0,
                    quality_profile: "HD".into(),
                    root_path: format!("/video/{i}").into(),
                    status: "available".into(),
                    metadata_json: json!({"network":"Guide", "episode_count":30,
                    "episode_file_count":15,"overview":"x".repeat(768), "poster_url":"poster"}),
                    created_at: now,
                    updated_at: now,
                })
                .collect();
            let control = Arc::new(MusicGateMockControl {
                tv_enabled: true,
                stamp: Some(Arc::default()),
                items,
                ..Default::default()
            });
            let mut st = test_state(true, true);
            st.control = control.clone();
            let cache = Arc::new(WebReadCache::new());
            let read = |p| {
                api_library_list(
                    State(st.clone()),
                    Extension(cache.clone()),
                    HeaderMap::new(),
                    Query(p),
                )
            };
            let old_start = Instant::now();
            let (old, full_bytes) = payload(
                api_library_list(
                    State(st.clone()),
                    Extension(Arc::new(WebReadCache::new())),
                    HeaderMap::new(),
                    Query(LibraryParams::default()),
                )
                .await,
            )
            .await;
            let old_time = old_start.elapsed();
            let start = Instant::now();
            let (index, lean_bytes) = payload(
                read(LibraryParams {
                    index: true,
                    ..Default::default()
                })
                .await,
            )
            .await;
            let cursor = index["cursor"].as_str().unwrap().to_owned();
            let positions = |s: String| LibraryParams {
                cursor: Some(cursor.clone()),
                positions: Some(s),
                ..Default::default()
            };
            let first = (0..60).map(|i| i.to_string()).collect::<Vec<_>>().join(",");
            let (page, page_bytes) = payload(read(positions(first)).await).await;
            let page_time = start.elapsed();
            assert_eq!(index["total"], n);
            assert_eq!(index["items"][0]["id"], "id-00000");
            assert_eq!(index["items"][1]["id"], "id-00001");
            assert_eq!(page["items"][59]["id"], "id-00059");
            assert!(index["items"][0].get("root_path").is_none());
            assert!(index["items"][0]["metadata_json"].get("overview").is_none());
            assert_eq!(index["items"][0]["metadata_json"]["network"], "Guide");
            assert_eq!(control.reads.load(TestOrdering::SeqCst), 2);
            assert_eq!(control.quality_count.load(TestOrdering::SeqCst), 60);
            assert_eq!(control.art_count.load(TestOrdering::SeqCst), 60);
            assert!(lean_bytes + page_bytes < full_bytes / 2);
            let ids = |v: &Value| {
                v["items"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|it| it["id"].as_str().unwrap().to_owned())
                    .collect::<std::collections::BTreeSet<_>>()
            };
            assert_eq!(ids(&old), ids(&index));
            let filtered = || LibraryParams {
                kind: Some("tv".into()),
                q: Some("Title 000".into()),
                ..Default::default()
            };
            let t = Instant::now();
            let (legacy, _) = payload(read(filtered()).await).await;
            let (chunk, _) = payload(
                read(LibraryParams {
                    cursor: Some("first".into()),
                    ..filtered()
                })
                .await,
            )
            .await;
            let second = chunk["next_cursor"].as_str().unwrap().to_string();
            let (last, _) = payload(
                read(LibraryParams {
                    cursor: Some(second.clone()),
                    ..filtered()
                })
                .await,
            )
            .await;
            let mut both = ids(&chunk);
            assert!(both.is_disjoint(&ids(&last)));
            both.extend(ids(&last));
            assert_eq!(both, ids(&legacy));
            eprintln!("library n={n} full={full_bytes}B {old_time:?} index={lean_bytes}B page={page_bytes}B {page_time:?} filtered legacy+cursor pair={:?}",t.elapsed());
            assert_eq!(
                read(LibraryParams {
                    cursor: Some(second),
                    ..Default::default()
                })
                .await
                .status(),
                StatusCode::CONFLICT
            );
            let (reverse, _) = payload(read(positions("82,14".into())).await).await;
            assert_eq!(reverse["items"][0]["id"], "id-00082");
            for bad in [
                "0,0".to_string(),
                n.to_string(),
                (0..61).map(|i| i.to_string()).collect::<Vec<_>>().join(","),
            ] {
                assert_eq!(read(positions(bad)).await.status(), StatusCode::BAD_REQUEST);
            }
            control
                .stamp
                .as_ref()
                .unwrap()
                .fetch_add(1, TestOrdering::SeqCst);
            assert_eq!(
                read(positions("0".into())).await.status(),
                StatusCode::CONFLICT
            );
            assert_eq!(
                read(LibraryParams {
                    check_revision: Some("0".into()),
                    ..Default::default()
                })
                .await
                .status(),
                StatusCode::CONFLICT
            );
        }
    }

    fn test_state_with_modules(
        tv_enabled: bool,
        music_enabled: bool,
        books_enabled: bool,
        illustrated_enabled: bool,
    ) -> WebAppState {
        let cfg = WebConfig {
            auth_token: None,
            ..Default::default()
        };
        WebAppState {
            cfg,
            control: Arc::new(MusicGateMockControl {
                tv_enabled,
                music_enabled,
                books_enabled,
                illustrated_enabled,
                ..Default::default()
            }),
            mcp: None,
            events: EventBus::default(),
        }
    }

    fn test_state(tv_enabled: bool, music_enabled: bool) -> WebAppState {
        test_state_with_modules(tv_enabled, music_enabled, false, false)
    }

    fn library_query(kind: &str) -> LibraryParams {
        LibraryParams {
            summary: false,
            kind: Some(kind.to_string()),
            q: None,
            availability: None,
            status: None,
            bucket_id: None,
            offset: None,
            limit: None,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn api_library_list_gates_music_on_media_music_module() {
        // Music disabled, TV enabled -> music denied on media-music, tv allowed.
        let st_no_music = test_state(true, false);
        let cache = Arc::new(WebReadCache::new());

        let resp_music_denied = api_library_list(
            State(st_no_music.clone()),
            Extension(Arc::clone(&cache)),
            HeaderMap::new(),
            Query(library_query("music")),
        )
        .await;
        assert_eq!(resp_music_denied.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = axum::body::to_bytes(resp_music_denied.into_body(), 64 * 1024)
            .await
            .unwrap();
        let json_body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json_body["module"], "media-music");

        let resp_tv_ok = api_library_list(
            State(st_no_music),
            Extension(Arc::clone(&cache)),
            HeaderMap::new(),
            Query(library_query("tv")),
        )
        .await;
        assert_eq!(resp_tv_ok.status(), StatusCode::OK);

        // Inverse: Music enabled, TV disabled -> music allowed, tv denied on media-tv.
        let st_no_tv = test_state(false, true);
        let cache_inv = Arc::new(WebReadCache::new());

        let resp_music_ok = api_library_list(
            State(st_no_tv.clone()),
            Extension(Arc::clone(&cache_inv)),
            HeaderMap::new(),
            Query(library_query("music")),
        )
        .await;
        assert_eq!(resp_music_ok.status(), StatusCode::OK);

        let resp_tv_denied = api_library_list(
            State(st_no_tv),
            Extension(cache_inv),
            HeaderMap::new(),
            Query(library_query("tv")),
        )
        .await;
        assert_eq!(resp_tv_denied.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body_tv = axum::body::to_bytes(resp_tv_denied.into_body(), 64 * 1024)
            .await
            .unwrap();
        let json_tv: Value = serde_json::from_slice(&body_tv).unwrap();
        assert_eq!(json_tv["module"], "media-tv");
    }

    async fn assert_library_list_denied(
        st: &WebAppState,
        cache: &Arc<WebReadCache>,
        kind: &str,
        expected_module: &str,
    ) {
        let resp = api_library_list(
            State(st.clone()),
            Extension(Arc::clone(cache)),
            HeaderMap::new(),
            Query(library_query(kind)),
        )
        .await;
        assert_eq!(
            resp.status(),
            StatusCode::SERVICE_UNAVAILABLE,
            "kind '{kind}' should be denied on '{expected_module}'"
        );
        let body = axum::body::to_bytes(resp.into_body(), 64 * 1024)
            .await
            .unwrap();
        let json_body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json_body["module"], expected_module);
    }

    async fn assert_library_list_ok(st: &WebAppState, cache: &Arc<WebReadCache>, kind: &str) {
        let resp = api_library_list(
            State(st.clone()),
            Extension(Arc::clone(cache)),
            HeaderMap::new(),
            Query(library_query(kind)),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK, "kind '{kind}' should be ok");
    }

    #[tokio::test]
    async fn reading_catalog_api_library_list_gates_modules_independently() {
        // TV only active -> music, book, audiobook, comic, manga all denied on their exact modules.
        let st_tv_only = test_state_with_modules(true, false, false, false);
        let cache_tv = Arc::new(WebReadCache::new());
        assert_library_list_ok(&st_tv_only, &cache_tv, "tv").await;
        assert_library_list_denied(&st_tv_only, &cache_tv, "music", "media-music").await;
        assert_library_list_denied(&st_tv_only, &cache_tv, "book", "media-books").await;
        assert_library_list_denied(&st_tv_only, &cache_tv, "audiobook", "media-books").await;
        assert_library_list_denied(&st_tv_only, &cache_tv, "comic", "media-illustrated").await;
        assert_library_list_denied(&st_tv_only, &cache_tv, "manga", "media-illustrated").await;

        // Books only active, TV disabled -> book/audiobook allowed, illustrated/music/tv denied.
        let st_books_only = test_state_with_modules(false, false, true, false);
        let cache_books = Arc::new(WebReadCache::new());
        assert_library_list_ok(&st_books_only, &cache_books, "book").await;
        assert_library_list_ok(&st_books_only, &cache_books, "audiobook").await;
        assert_library_list_denied(&st_books_only, &cache_books, "comic", "media-illustrated")
            .await;
        assert_library_list_denied(&st_books_only, &cache_books, "manga", "media-illustrated")
            .await;
        assert_library_list_denied(&st_books_only, &cache_books, "tv", "media-tv").await;
        assert_library_list_denied(&st_books_only, &cache_books, "music", "media-music").await;

        // Illustrated only active, TV disabled -> comic/manga allowed, books/music/tv denied.
        let st_illustrated_only = test_state_with_modules(false, false, false, true);
        let cache_illustrated = Arc::new(WebReadCache::new());
        assert_library_list_ok(&st_illustrated_only, &cache_illustrated, "comic").await;
        assert_library_list_ok(&st_illustrated_only, &cache_illustrated, "manga").await;
        assert_library_list_denied(
            &st_illustrated_only,
            &cache_illustrated,
            "book",
            "media-books",
        )
        .await;
        assert_library_list_denied(
            &st_illustrated_only,
            &cache_illustrated,
            "audiobook",
            "media-books",
        )
        .await;
        assert_library_list_denied(&st_illustrated_only, &cache_illustrated, "tv", "media-tv")
            .await;
        assert_library_list_denied(
            &st_illustrated_only,
            &cache_illustrated,
            "music",
            "media-music",
        )
        .await;

        // Missing/unknown or restricted kind fails closed even when all modules are enabled.
        let st_all = test_state_with_modules(true, true, true, true);
        let cache_all = Arc::new(WebReadCache::new());
        for bad_kind in ["adult", "unknown_kind"] {
            let resp = api_library_list(
                State(st_all.clone()),
                Extension(Arc::clone(&cache_all)),
                HeaderMap::new(),
                Query(library_query(bad_kind)),
            )
            .await;
            assert_eq!(
                resp.status(),
                StatusCode::BAD_REQUEST,
                "kind '{bad_kind}' should fail closed"
            );
        }
    }

    struct CatalogErrorBoundaryMockControl;

    impl CatalogErrorBoundaryMockControl {
        fn resolve(id: &str) -> Result<Value> {
            match id {
                "absent-sentinel-secret-id-xyz" => Err(MonarrError::NotFound(format!(
                    "catalog item '{id}' not found"
                ))),
                "hidden-sentinel-secret-id-xyz" => Err(MonarrError::NotFound(format!(
                    "disabled catalog row '{id}' unavailable"
                ))),
                "disabled-module-id" => Err(MonarrError::ModuleDisabled(ModuleId::MediaTv)),
                "ok-id" => Ok(json!({
                    "id": id,
                    "poster_url": format!("/api/v1/artwork/{id}?kind=poster"),
                })),
                _ => Err(MonarrError::NotFound(format!("unknown '{id}'"))),
            }
        }
    }

    #[async_trait]
    impl ControlPlane for CatalogErrorBoundaryMockControl {
        async fn status_json(&self) -> Result<Value> {
            Ok(json!({}))
        }

        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            Vec::new()
        }

        async fn toggle_module(&self, _id: ModuleId, _enabled: bool) -> Result<ModuleDescriptor> {
            Err(MonarrError::Policy("not implemented".into()))
        }

        async fn get_redacted_config(&self) -> Result<Value> {
            Ok(json!({}))
        }

        async fn patch_config(&self, _patch: Value) -> Result<Value> {
            Ok(json!({}))
        }

        async fn tv_series_detail(&self, item_id: &str) -> Result<Value> {
            Self::resolve(item_id)
        }

        async fn movie_detail(&self, item_id: &str) -> Result<Value> {
            Self::resolve(item_id)
        }

        async fn library_item_provenance(&self, item_id: &str) -> Result<Value> {
            Self::resolve(item_id)
        }

        async fn rename_preview(&self, item_id: &str) -> Result<Value> {
            Self::resolve(item_id)
        }

        async fn artwork_candidates(&self, item_id: &str, _kind: &str) -> Result<Value> {
            Self::resolve(item_id)
        }

        async fn catalog_delete_preview(&self, id: &str) -> Result<Value> {
            Self::resolve(id)
        }

        async fn library_item_search(
            &self,
            item_id: &str,
            _profile: Option<&str>,
        ) -> Result<Value> {
            Self::resolve(item_id)
        }

        async fn probe_media_file(&self, item_id: &str, _file_id: &str) -> Result<Value> {
            Self::resolve(item_id)
        }
    }

    fn catalog_boundary_test_state(auth_token: Option<&str>) -> WebAppState {
        let cfg = WebConfig {
            auth_token: auth_token.map(|t| monarr_core::SecretString::new(t.to_string())),
            ..Default::default()
        };
        WebAppState {
            cfg,
            control: Arc::new(CatalogErrorBoundaryMockControl),
            mcp: None,
            events: EventBus::default(),
        }
    }

    async fn call_scoped_catalog_endpoint(st: &WebAppState, endpoint: &str, id: &str) -> Response {
        match endpoint {
            "tv" => {
                api_tv_detail(
                    State(st.clone()),
                    HeaderMap::new(),
                    AxumPath(id.to_string()),
                )
                .await
            }
            "movies" => {
                api_movie_detail(
                    State(st.clone()),
                    HeaderMap::new(),
                    AxumPath(id.to_string()),
                )
                .await
            }
            "provenance" => {
                api_library_provenance(
                    State(st.clone()),
                    None,
                    HeaderMap::new(),
                    AxumPath(id.to_string()),
                )
                .await
            }
            "rename-preview" => {
                api_library_rename_preview(
                    State(st.clone()),
                    HeaderMap::new(),
                    AxumPath(id.to_string()),
                )
                .await
            }
            "artwork-candidates" => {
                api_artwork_candidates(
                    State(st.clone()),
                    HeaderMap::new(),
                    AxumPath(id.to_string()),
                    Query(ArtworkCandidatesQuery { kind: None }),
                )
                .await
            }
            "delete-preview" => {
                use axum::body::Body;
                use axum::http::Request;
                use tower::ServiceExt;
                crate::parity_routes::router()
                    .with_state(st.clone())
                    .oneshot(
                        Request::builder()
                            .uri(format!("/api/v1/library/{id}/delete-preview"))
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap()
            }
            "search" => {
                api_library_search(
                    State(st.clone()),
                    HeaderMap::new(),
                    AxumPath(id.to_string()),
                    axum::body::Bytes::new(),
                )
                .await
            }
            "file-probe" => {
                use axum::body::Body;
                use axum::http::{Method, Request};
                use tower::ServiceExt;
                crate::parity_routes::router()
                    .with_state(st.clone())
                    .oneshot(
                        Request::builder()
                            .method(Method::POST)
                            .uri(format!("/api/v1/library/{id}/files/file-1/probe"))
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap()
            }
            other => panic!("unexpected endpoint {other}"),
        }
    }

    #[tokio::test]
    async fn p13a_catalog_error_boundaries_hide_secret_ids_and_distinguish_nothing() {
        let st = catalog_boundary_test_state(None);
        let absent_id = "absent-sentinel-secret-id-xyz";
        let hidden_id = "hidden-sentinel-secret-id-xyz";

        let endpoints = [
            "tv",
            "movies",
            "provenance",
            "delete-preview",
            "rename-preview",
            "artwork-candidates",
            "search",
            "file-probe",
        ];
        for endpoint in endpoints {
            let absent_resp = call_scoped_catalog_endpoint(&st, endpoint, absent_id).await;
            let hidden_resp = call_scoped_catalog_endpoint(&st, endpoint, hidden_id).await;
            assert_eq!(absent_resp.status(), StatusCode::NOT_FOUND, "{endpoint}");
            assert_eq!(hidden_resp.status(), StatusCode::NOT_FOUND, "{endpoint}");

            let absent_bytes = axum::body::to_bytes(absent_resp.into_body(), 64 * 1024)
                .await
                .unwrap();
            let hidden_bytes = axum::body::to_bytes(hidden_resp.into_body(), 64 * 1024)
                .await
                .unwrap();
            assert_eq!(
                absent_bytes, hidden_bytes,
                "{endpoint} must be indistinguishable"
            );

            let body_str = String::from_utf8_lossy(&absent_bytes);
            assert!(
                !body_str.contains("sentinel-secret-id-xyz"),
                "{endpoint} echoed sentinel id: {body_str}"
            );
            let json_body: Value = serde_json::from_slice(&absent_bytes).unwrap();
            assert_eq!(json_body["error"], "catalog item not found", "{endpoint}");

            // Other failures (e.g. ModuleDisabled) remain preserved.
            let disabled_resp =
                call_scoped_catalog_endpoint(&st, endpoint, "disabled-module-id").await;
            assert_eq!(
                disabled_resp.status(),
                StatusCode::SERVICE_UNAVAILABLE,
                "{endpoint}"
            );
            assert_eq!(
                disabled_resp
                    .headers()
                    .get("x-monarr-module-unavailable")
                    .and_then(|v| v.to_str().ok()),
                Some("1"),
                "{endpoint}"
            );

            // Positive payloads and unsigned artwork sanitization remain preserved.
            let ok_resp = call_scoped_catalog_endpoint(&st, endpoint, "ok-id").await;
            assert_eq!(ok_resp.status(), StatusCode::OK, "{endpoint}");
            let ok_bytes = axum::body::to_bytes(ok_resp.into_body(), 64 * 1024)
                .await
                .unwrap();
            let ok_json: Value = serde_json::from_slice(&ok_bytes).unwrap();
            assert_eq!(ok_json["id"], "ok-id", "{endpoint}");
            assert!(ok_json.get("poster_url").is_none(), "{endpoint}");
        }

        // Auth gate remains preserved.
        let authed_st = catalog_boundary_test_state(Some("secret-token"));
        for endpoint in endpoints {
            let unauth_resp = call_scoped_catalog_endpoint(&authed_st, endpoint, absent_id).await;
            assert_eq!(unauth_resp.status(), StatusCode::UNAUTHORIZED, "{endpoint}");
        }
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct RecordedWantedSearch {
        kind: MediaKind,
        cutoff: bool,
        limit: usize,
        preview_only: bool,
        after: Option<String>,
        expected_selection_revision: Option<String>,
    }

    struct WantedSearchMockControl {
        calls: std::sync::Mutex<Vec<RecordedWantedSearch>>,
        selection_revision: String,
    }

    impl WantedSearchMockControl {
        fn new() -> Self {
            Self {
                calls: std::sync::Mutex::new(Vec::new()),
                selection_revision: "a".repeat(64),
            }
        }
    }

    #[async_trait]
    impl ControlPlane for WantedSearchMockControl {
        async fn status_json(&self) -> Result<Value> {
            Ok(json!({}))
        }

        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            Vec::new()
        }

        async fn toggle_module(&self, _id: ModuleId, _enabled: bool) -> Result<ModuleDescriptor> {
            Err(MonarrError::Policy("not implemented".into()))
        }

        async fn get_redacted_config(&self) -> Result<Value> {
            Ok(json!({}))
        }

        async fn patch_config(&self, _patch: Value) -> Result<Value> {
            Ok(json!({}))
        }

        async fn wanted_missing(&self, _kind: Option<MediaKind>) -> Result<Value> {
            Ok(json!({ "items": [], "total": 0 }))
        }

        async fn wanted_cutoff(&self, _kind: Option<MediaKind>) -> Result<Value> {
            Ok(json!({ "items": [], "total": 0 }))
        }

        async fn wanted_search(
            &self,
            kind: MediaKind,
            cutoff: bool,
            limit: usize,
            preview_only: bool,
            after: Option<String>,
        ) -> Result<Value> {
            self.wanted_search_with_selection(kind, cutoff, limit, preview_only, after, None)
                .await
        }

        async fn wanted_search_with_selection(
            &self,
            kind: MediaKind,
            cutoff: bool,
            limit: usize,
            preview_only: bool,
            after: Option<String>,
            expected_selection_revision: Option<String>,
        ) -> Result<Value> {
            self.calls
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(RecordedWantedSearch {
                    kind,
                    cutoff,
                    limit,
                    preview_only,
                    after,
                    expected_selection_revision: expected_selection_revision.clone(),
                });
            if let Some(expected) = expected_selection_revision {
                if expected != self.selection_revision {
                    return Err(MonarrError::Policy("wanted selection changed".into()));
                }
            }
            Ok(json!({
                "kind": kind.as_str(),
                "cutoff": cutoff,
                "preview_only": preview_only,
                "count": 0,
                "has_more": false,
                "next_after": Value::Null,
                "items": [],
                "selection_revision": self.selection_revision,
            }))
        }
    }

    fn wanted_search_test_state(
        auth_token: Option<&str>,
        control: Arc<dyn ControlPlane>,
    ) -> WebAppState {
        let cfg = WebConfig {
            auth_token: auth_token.map(|t| monarr_core::SecretString::new(t.to_string())),
            ..Default::default()
        };
        WebAppState {
            cfg,
            control,
            mcp: None,
            events: EventBus::default(),
        }
    }

    fn test_principal_with_admin(is_admin: bool) -> auth::AuthPrincipal {
        auth::AuthPrincipal {
            kind: "session".to_string(),
            user_id: Some("u-1".to_string()),
            username: if is_admin { "admin" } else { "viewer" }.to_string(),
            role: if is_admin { "admin" } else { "requester" }.to_string(),
            is_admin,
            movie_quota_limit: None,
            tv_quota_limit: None,
            raw_user: None,
        }
    }

    #[tokio::test]
    async fn p07_wanted_search_routes_enforce_admin_auth_and_validation() {
        use axum::body::Body;
        use axum::http::{Method, Request};
        use tower::ServiceExt;

        let mock = Arc::new(WantedSearchMockControl::new());
        let st = wanted_search_test_state(Some("secret-token"), mock.clone());
        let app = crate::build_router(st.clone(), None);

        // Unauthenticated requests are rejected with 401.
        for uri in [
            "/api/v1/wanted/missing/search",
            "/api/v1/wanted/cutoff/search",
        ] {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::POST)
                        .uri(uri)
                        .header("content-type", "application/json")
                        .body(Body::from(r#"{"kind":"tv"}"#))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "{uri}");
        }

        // Non-admin principal is rejected with 403.
        let cache = Arc::new(WebReadCache::new());
        let non_admin_resp = api_wanted_missing_search(
            State(st.clone()),
            Extension(Arc::clone(&cache)),
            Some(Extension(Some(test_principal_with_admin(false)))),
            HeaderMap::new(),
            axum::body::Bytes::from_static(br#"{"kind":"tv"}"#),
        )
        .await;
        assert_eq!(non_admin_resp.status(), StatusCode::FORBIDDEN);

        // Missing principal without token is rejected with 401.
        let no_token_st = wanted_search_test_state(None, mock.clone());
        let unauth_direct = api_wanted_cutoff_search(
            State(no_token_st),
            Extension(Arc::clone(&cache)),
            None,
            HeaderMap::new(),
            axum::body::Bytes::from_static(br#"{"kind":"movie"}"#),
        )
        .await;
        assert_eq!(unauth_direct.status(), StatusCode::UNAUTHORIZED);

        // Invalid payloads are rejected with 400 before invoking ControlPlane.
        let too_long_after = "a".repeat(513);
        let valid_rev = "a".repeat(64);
        let short_rev = "a".repeat(63);
        let long_rev = "a".repeat(65);
        let upper_rev = "A".repeat(64);
        let non_hex_rev = format!("{}g", "a".repeat(63));
        let invalid_bodies = [
            String::new(),
            r#"["tv"]"#.to_string(),
            r#"{}"#.to_string(),
            r#"{"kind":"tv","extra":1}"#.to_string(),
            r#"{"kind":"music"}"#.to_string(),
            r#"{"kind":"adult"}"#.to_string(),
            r#"{"kind":"series"}"#.to_string(),
            r#"{"kind":"tv","limit":0}"#.to_string(),
            r#"{"kind":"tv","limit":26}"#.to_string(),
            r#"{"kind":"tv","after":""}"#.to_string(),
            r#"{"kind":"tv","after":" leading"}"#.to_string(),
            r#"{"kind":"tv","after":"trailing "}"#.to_string(),
            "{\"kind\":\"tv\",\"after\":\"bad\\u0000key\"}".to_string(),
            "{\"kind\":\"tv\",\"after\":\"bad\\nkey\"}".to_string(),
            format!(r#"{{"kind":"tv","after":"{too_long_after}"}}"#),
            r#"{"kind":"tv","preview_only":false}"#.to_string(),
            r#"{"kind":"tv","preview_only":false,"after":"cursor-1"}"#.to_string(),
            r#"{"kind":"tv","preview_only":false,"expected_selection_revision":null}"#.to_string(),
            r#"{"kind":"tv","preview_only":false,"expected_selection_revision":123}"#.to_string(),
            r#"{"kind":"tv","preview_only":false,"expected_selection_revision":""}"#.to_string(),
            format!(
                r#"{{"kind":"tv","preview_only":false,"expected_selection_revision":"{short_rev}"}}"#
            ),
            format!(
                r#"{{"kind":"tv","preview_only":false,"expected_selection_revision":"{long_rev}"}}"#
            ),
            format!(
                r#"{{"kind":"tv","preview_only":false,"expected_selection_revision":"{upper_rev}"}}"#
            ),
            format!(
                r#"{{"kind":"tv","preview_only":false,"expected_selection_revision":"{non_hex_rev}"}}"#
            ),
            format!(r#"{{"kind":"tv","expected_selection_revision":"{valid_rev}"}}"#),
            format!(
                r#"{{"kind":"tv","preview_only":true,"expected_selection_revision":"{valid_rev}"}}"#
            ),
        ];
        for raw in invalid_bodies {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::POST)
                        .uri("/api/v1/wanted/missing/search")
                        .header("authorization", "Bearer secret-token")
                        .header("content-type", "application/json")
                        .body(Body::from(raw.clone()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "body={raw}");
        }
        let cutoff_missing_rev = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v1/wanted/cutoff/search")
                    .header("authorization", "Bearer secret-token")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"kind":"movie","preview_only":false}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(cutoff_missing_rev.status(), StatusCode::BAD_REQUEST);
        assert!(mock.calls.lock().unwrap().is_empty());

        // Valid missing search with defaults: limit=5, preview_only=true, after=None, expected_selection_revision=None.
        let resp_missing = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v1/wanted/missing/search")
                    .header("authorization", "Bearer secret-token")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"kind":"tv"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp_missing.status(), StatusCode::OK);

        // Valid cutoff search with explicit bounds, max 512-byte after key, and valid selection revision.
        let max_after = "k".repeat(512);
        let resp_cutoff = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v1/wanted/cutoff/search")
                    .header("authorization", "Bearer secret-token")
                    .header("content-type", "application/json")
                    .body(Body::from(format!(
                        r#"{{"kind":"movie","limit":25,"preview_only":false,"after":"{max_after}","expected_selection_revision":"{valid_rev}"}}"#
                    )))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp_cutoff.status(), StatusCode::OK);

        // Valid guarded live search with matching expected_selection_revision.
        let resp_guarded = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v1/wanted/missing/search")
                    .header("authorization", "Bearer secret-token")
                    .header("content-type", "application/json")
                    .body(Body::from(format!(
                        r#"{{"kind":"tv","limit":5,"preview_only":false,"expected_selection_revision":"{valid_rev}"}}"#
                    )))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp_guarded.status(), StatusCode::OK);

        // Stale expected_selection_revision maps Policy("wanted selection changed") to 409 Conflict.
        let stale_rev = "b".repeat(64);
        let resp_conflict = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v1/wanted/missing/search")
                    .header("authorization", "Bearer secret-token")
                    .header("content-type", "application/json")
                    .body(Body::from(format!(
                        r#"{{"kind":"tv","limit":5,"preview_only":false,"expected_selection_revision":"{stale_rev}"}}"#
                    )))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp_conflict.status(), StatusCode::CONFLICT);

        // Existing GET wanted endpoints remain unaffected.
        let resp_get = app
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/v1/wanted/missing")
                    .header("authorization", "Bearer secret-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp_get.status(), StatusCode::OK);

        let recorded = mock.calls.lock().unwrap().clone();
        assert_eq!(
            recorded,
            vec![
                RecordedWantedSearch {
                    kind: MediaKind::Tv,
                    cutoff: false,
                    limit: 5,
                    preview_only: true,
                    after: None,
                    expected_selection_revision: None,
                },
                RecordedWantedSearch {
                    kind: MediaKind::Movie,
                    cutoff: true,
                    limit: 25,
                    preview_only: false,
                    after: Some(max_after),
                    expected_selection_revision: Some(valid_rev.clone()),
                },
                RecordedWantedSearch {
                    kind: MediaKind::Tv,
                    cutoff: false,
                    limit: 5,
                    preview_only: false,
                    after: None,
                    expected_selection_revision: Some(valid_rev),
                },
                RecordedWantedSearch {
                    kind: MediaKind::Tv,
                    cutoff: false,
                    limit: 5,
                    preview_only: false,
                    after: None,
                    expected_selection_revision: Some(stale_rev),
                },
            ]
        );
    }

    struct NativeCalendarIcsMock;

    #[async_trait::async_trait]
    impl monarr_kernel::ControlPlane for NativeCalendarIcsMock {
        async fn status_json(&self) -> Result<Value> {
            Ok(json!({ "status": "ok" }))
        }
        async fn list_modules(&self) -> Vec<monarr_core::ModuleDescriptor> {
            Vec::new()
        }
        async fn toggle_module(
            &self,
            id: monarr_core::ModuleId,
            _enabled: bool,
        ) -> Result<monarr_core::ModuleDescriptor> {
            Err(monarr_core::MonarrError::ModuleNotCompiled(id))
        }
        async fn get_redacted_config(&self) -> Result<Value> {
            Ok(json!({}))
        }
        async fn patch_config(&self, _patch: Value) -> Result<Value> {
            Ok(json!({}))
        }
        async fn seerr_auth_check(&self) -> Result<Value> {
            Ok(json!({
                "setup_required": false,
                "users_total": 1,
            }))
        }
        async fn seerr_validate_session(&self, token: &str) -> Result<Value> {
            if token == "req-cal-session" {
                Ok(json!({
                    "valid": true,
                    "user": {
                        "id": "user-req-1",
                        "username": "requester",
                        "role": "requester",
                    }
                }))
            } else {
                Ok(json!({ "valid": false }))
            }
        }
        async fn calendar_events(
            &self,
            _start: Option<&str>,
            _end: Option<&str>,
            _include_unmonitored: bool,
            _horizon_overlay: Option<&str>,
        ) -> Result<Value> {
            Ok(json!({
                "count": 5,
                "items": [
                    {
                        "id": "tv-ep-1",
                        "kind": "tv",
                        "series_title": "Severance",
                        "title": "Hello\r\nInjected;Comma,Title",
                        "season": 2,
                        "episode": 1,
                        "air_date_utc": "2026-12-15T02:00:00Z"
                    },
                    {
                        "id": "movie-1",
                        "kind": "movie",
                        "title": "Dune: Messiah",
                        "release_date": "2026-12-18"
                    },
                    {
                        "id": "music-1",
                        "kind": "music",
                        "artist_name": "Boards of Canada",
                        "title": "Geogaddi",
                        "release_date": "2026-12-20"
                    },
                    {
                        "id": "book-1",
                        "kind": "books",
                        "author_name": "Ursula K. Le Guin",
                        "title": "Earthsea",
                        "release_date": "2026-12-22"
                    },
                    {
                        "id": "restricted-1",
                        "kind": "adult",
                        "title": "Should Never Leak",
                        "release_date": "2026-12-23"
                    }
                ]
            }))
        }
    }

    #[tokio::test]
    async fn api_calendar_ics_enforces_auth_filters_restricted_and_renders_rfc5545_without_compat()
    {
        use axum::body::Body;
        use axum::http::{Method, Request};
        use tower::ServiceExt;

        let cfg = monarr_core::config::WebConfig {
            auth_token: Some(monarr_core::SecretString::new("cal-secret-token")),
            enable_sonarr_compat: false,
            enable_radarr_compat: false,
            enable_lidarr_compat: false,
            enable_seerr_compat: false,
            enable_torznab_proxy: false,
            ..Default::default()
        };
        assert!(!cfg.enable_sonarr_compat);
        assert!(!cfg.enable_radarr_compat);
        assert!(!cfg.enable_lidarr_compat);
        assert!(!cfg.enable_seerr_compat);
        assert!(!cfg.enable_torznab_proxy);

        let st = WebAppState {
            cfg,
            control: Arc::new(NativeCalendarIcsMock),
            mcp: None,
            events: monarr_core::EventBus::default(),
        };
        let app = crate::build_router(st, None);

        // 1) Unauthenticated request fails closed with 401.
        let unauth = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/v1/calendar.ics")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        // 2) Query-param credential bypass (?apikey= and ?token=) fails closed with 401.
        for uri in [
            "/api/v1/calendar.ics?apikey=cal-secret-token",
            "/api/v1/calendar.ics?token=cal-secret-token",
        ] {
            let query_bypass = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::GET)
                        .uri(uri)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                query_bypass.status(),
                StatusCode::UNAUTHORIZED,
                "expected 401 for {uri}"
            );
        }

        // 3) Authenticated non-admin requester session fails closed with 403.
        let non_admin = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/v1/calendar.ics")
                    .header(header::COOKIE, "monarr_session=req-cal-session")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(non_admin.status(), StatusCode::FORBIDDEN);

        // 4) Authorized admin Bearer request succeeds with text/calendar RFC 5545 output and zero compat flags.
        let ok = app
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/v1/calendar.ics")
                    .header(header::AUTHORIZATION, "Bearer cal-secret-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok.status(), StatusCode::OK);
        assert_eq!(
            ok.headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("text/calendar; charset=utf-8")
        );
        let body = String::from_utf8(
            axum::body::to_bytes(ok.into_body(), 1024 * 1024)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(body.starts_with("BEGIN:VCALENDAR\r\n"));
        assert!(body.contains("PRODID:-//Monarr//Native Calendar//EN\r\n"));
        assert!(body.contains("BEGIN:VEVENT\r\n"));
        assert!(body.contains("SUMMARY:Severance S02E01 - Hello\\nInjected\\;Comma\\,Title\r\n"));
        assert!(body.contains("DTSTART:20261215T020000Z\r\n"));
        assert!(body.contains("DTEND:20261215T030000Z\r\n"));
        assert!(body.contains("SUMMARY:Dune: Messiah\r\n"));
        assert!(body.contains("DTSTART;VALUE=DATE:20261218\r\n"));
        assert!(body.contains("DTEND;VALUE=DATE:20261219\r\n"));
        assert!(body.contains("SUMMARY:Boards of Canada - Geogaddi\r\n"));
        assert!(body.contains("SUMMARY:Ursula K. Le Guin - Earthsea\r\n"));
        assert!(!body.contains("Should Never Leak"));
        assert!(body.ends_with("END:VCALENDAR\r\n"));
        assert!(!body.replace("\r\n", "").contains('\n'));
    }

    #[tokio::test]
    async fn api_manual_import_rejects_traversal_relative_and_symlink_paths() {
        use axum::body::Body;
        use axum::http::{Method, Request};
        use tower::ServiceExt;

        let ctrl = Arc::new(NativeCalendarIcsMock);
        let state = WebAppState {
            cfg: WebConfig {
                auth_token: Some(monarr_core::SecretString::new("mi-secret-token")),
                ..Default::default()
            },
            control: ctrl,
            mcp: None,
            events: EventBus::default(),
        };
        let app = crate::build_router(state, None);
        let dir = std::env::temp_dir().join(format!("monarr-media-mi-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let sym_dir = dir.join("link-inbox");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&dir, &sym_dir).unwrap();

        let mut bad_gets = vec![
            "/api/v1/manual-import?folder=/downloads/../etc".to_string(),
            "/api/v1/manual-import?folder=relative/inbox".to_string(),
            "/api/v1/manual-import?folder=C:%5Cdownloads%5Cinbox".to_string(),
        ];
        #[cfg(unix)]
        bad_gets.push(format!(
            "/api/v1/manual-import?folder={}",
            sym_dir.to_string_lossy()
        ));

        for uri in bad_gets {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::GET)
                        .uri(&uri)
                        .header(header::AUTHORIZATION, "Bearer mi-secret-token")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "GET {uri}");
        }

        for body in [
            json!({ "items": [{ "path": "/downloads/../etc/passwd", "catalog_item_id": "m1" }] }),
            json!({ "items": [{ "path": "relative/ep.mkv", "catalog_item_id": "m1" }] }),
        ] {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::POST)
                        .uri("/api/v1/manual-import")
                        .header(header::AUTHORIZATION, "Bearer mi-secret-token")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(body.to_string()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "POST {body}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
