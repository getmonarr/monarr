//! Library, TV, movie, metadata, Plex, artwork, wanted, activity, profiles, naming, requests, and retention REST handlers.

use crate::auth;
use crate::handlers_transfers::{cache_and_redact_search_urls, resolve_cached_search_url};
use crate::middleware::{
    bytes_json_response, check_auth, json_control_result, json_err, monarr_err_response,
    parse_optional_json_body,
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
use monarr_core::ModuleId;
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

#[derive(Debug, Deserialize)]
pub(crate) struct LibraryParams {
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
}

#[derive(Debug, Deserialize)]
pub(crate) struct ExplainParams {
    title: Option<String>,
    profile: Option<String>,
    kind: Option<String>,
    item_id: Option<String>,
    size_bytes: Option<u64>,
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
    item_id: Option<String>,
    limit: Option<usize>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct BlocklistParams {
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
        let required = match k {
            MediaKind::Movie => ModuleId::MediaMovies,
            MediaKind::Subtitle => ModuleId::MediaSubtitles,
            MediaKind::ChannelFeed => ModuleId::MediaFeeds,
            MediaKind::LiveChannel => ModuleId::LiveTv,
            _ => ModuleId::MediaTv,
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
    let has_paging = p.offset.is_some() || p.limit.is_some();

    if kind.is_none()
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
    let item_buckets = st.control.catalog_item_buckets().await.unwrap_or_default();
    let now = chrono::Utc::now();
    let matched: Vec<&CatalogItem> = items
        .iter()
        .filter(|item| kind.is_none_or(|k| item.kind == k))
        .filter(|item| match bucket_filter.as_deref() {
            Some(bf) => item_buckets.get(&item.id).map(String::as_str) == Some(bf),
            None => true,
        })
        .filter(|item| {
            let Some(ref q) = q_needle else {
                return true;
            };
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
        .filter(|item| {
            let Some(ref af) = avail_filter else {
                return true;
            };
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
        .collect();

    let total = matched.len();
    let art_enrich = st
        .control
        .library_artwork_enrichment()
        .await
        .unwrap_or_else(|_| json!({ "artwork_mode": "off", "items": {} }));
    let clamped_limit = p.limit.map(|lim| lim.clamp(1, 500));
    if has_paging {
        let offset = p.offset.unwrap_or(0);
        let iter = matched.into_iter().skip(offset);
        let paged_items: Vec<&CatalogItem> = match clamped_limit {
            Some(lim) => iter.take(lim).collect(),
            None => iter.collect(),
        };
        let enriched: Vec<Value> = paged_items
            .into_iter()
            .map(|item| {
                let mut val = enrich_library_item_value(item, now);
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
            "offset": offset,
        });
        if let Some(lim) = clamped_limit {
            payload["limit"] = json!(lim);
        }
        Json(payload).into_response()
    } else {
        let enriched: Vec<Value> = matched
            .into_iter()
            .map(|item| {
                let mut val = enrich_library_item_value(item, now);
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
        Json(json!({
            "items": enriched,
            "total": total,
        }))
        .into_response()
    }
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
    json_control_result(st.control.unified_search(q, p.sources.as_deref()).await)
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
    let Some(title) = p.title.as_deref() else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "missing required query parameter 'title'",
        );
    };
    let ep_parsed = parse_episode_title(title);
    let mv_parsed = parse_movie_title(title);
    if let Ok(mut v) = st
        .control
        .interactive_search(
            p.item_id.as_deref().unwrap_or("__explain__"),
            json!({
                "__explain_only": true,
                "title": title,
                "profile": p.profile,
                "kind": p.kind,
                "size_bytes": p.size_bytes.unwrap_or(0),
            }),
        )
        .await
    {
        if v.get("total_score").is_some()
            || v.get("explanation").is_some()
            || v.get("decision").is_some()
            || v.get("canonical").and_then(Value::as_bool) == Some(true)
        {
            if let Some(obj) = v.as_object_mut() {
                obj.entry("sonarr_parse".to_string())
                    .or_insert_with(|| serde_json::to_value(&ep_parsed).unwrap_or_default());
                obj.entry("radarr_parse".to_string())
                    .or_insert_with(|| serde_json::to_value(&mv_parsed).unwrap_or_default());
            }
            return Json(v).into_response();
        }
    }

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

    let mut profile = qps_res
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
                .or_else(|| arr.first())?;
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
        })
        .unwrap_or_else(|| monarr_scoring::ArrQualityProfile::preset(profile_ident, kind));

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

    let release_profiles: Vec<monarr_scoring::ReleaseProfile> = rps_res
        .ok()
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default()
        .into_iter()
        .filter_map(|row| {
            let inner = row.get("profile_json").cloned().unwrap_or(row);
            serde_json::from_value(inner).ok()
        })
        .collect();

    let delay_profile: monarr_scoring::DelayProfile = dps_res
        .ok()
        .and_then(|v| v.as_array().and_then(|a| a.first()).cloned())
        .and_then(|row| {
            let inner = row.get("profile_json").cloned().unwrap_or(row);
            serde_json::from_value(inner).ok()
        })
        .unwrap_or_default();

    let domain = if kind == MediaKind::Movie {
        monarr_scoring::DomainDecisionContext::Movie {
            parsed: &mv_parsed,
            runtime_mins: 120,
            movie_is_available: true,
            availability_label: "released",
            allow_hardcoded_subs: false,
            whitelisted_hardcoded_subs: Vec::new(),
            original_language: None,
        }
    } else {
        monarr_scoring::DomainDecisionContext::Tv {
            parsed: &ep_parsed,
            is_anime: false,
            episode_runtimes_mins: vec![45],
            episode_air_dates: Vec::new(),
            allow_multi_season: true,
            allow_split_episode: true,
            season_pack_only: false,
            original_language: None,
        }
    };

    let eval_input = monarr_scoring::DecisionEvaluationInput {
        release_title: title.to_string(),
        protocol: "torrent".to_string(),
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
        profile: &profile,
        custom_formats: &custom_formats,
        delay_profile: &delay_profile,
        release_profiles: &release_profiles,
        item_tags: &[],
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
    json_control_result(st.control.tv_series_detail(&id).await)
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
    json_control_result(st.control.movie_detail(&id).await)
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
    let Some(folder) = q.folder.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "missing required query parameter 'folder'",
        );
    };
    let kind = match parse_optional_media_kind(q.kind.as_deref()) {
        Ok(k) => k,
        Err(resp) => return resp,
    };
    json_control_result(st.control.manual_import_preview(folder, kind).await)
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
        &cache,
        &full_key,
        true,
        &q,
        || cache.get_wanted_cutoff(&st, kind),
        || st.control.wanted_cutoff(kind),
    )
    .await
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
    json_control_result(st.control.rename_preview(&id).await)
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
    json_control_result(st.control.quality_profile_upsert(body).await)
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
    let Some(kind) = MediaKind::parse(&kind_str) else {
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
    let Some(kind) = MediaKind::parse(&kind_str) else {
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

pub(crate) async fn api_plex_auth_pin_check(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<PlexPinCheckQuery>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(
        st.control
            .plex_auth_pin_check(id, q.apply.unwrap_or(false), q.server_url)
            .await,
    )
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
    json_control_result(st.control.artwork_candidates(&id, kind).await)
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

pub(crate) async fn api_library_provenance(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.library_item_provenance(&id).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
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
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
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

pub(crate) async fn api_policy_sync(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let Some(bundle_id) = body.get("bundle_id").and_then(|v| v.as_str()) else {
        return json_err(StatusCode::BAD_REQUEST, "missing 'bundle_id'");
    };
    let dry_run = body.get("dry_run").and_then(|v| v.as_bool());
    match st.control.sync_policy_bundle(bundle_id, dry_run).await {
        Ok(v) => Json(v).into_response(),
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
            auth::redact_requests_feed_for_principal(&mut v, principal.as_ref());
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
    auth::submit_request_normalized(&st, principal.as_ref(), body).await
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
    auth::approve_request_normalized(&st, &id, opts).await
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
    let dry_run = payload.get("dry_run").and_then(Value::as_bool);
    json_control_result(st.control.retention_queue_execute(dry_run).await)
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
