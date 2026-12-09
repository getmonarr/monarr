//! Transfer, indexer, search URL cache, guardian, cross-seed, and racer REST handlers.

use crate::middleware::{
    bytes_json_response, check_auth, json_control_result, json_err, monarr_err_response,
    parse_optional_json_body,
};
use crate::transfer_ops;
use crate::WebAppState;
use crate::WebReadCache;
use axum::body::Bytes;
use axum::extract::Extension;
use axum::extract::Path as AxumPath;
use axum::extract::Query;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::response::Response;
use axum::Json;
use monarr_core::redact_url_secrets;
use monarr_core::AddTransferRequest;
use monarr_core::DeletePolicy;
use monarr_core::MonarrError;
use monarr_core::SearchQuery;
use monarr_core::TransferAction;
use monarr_core::TransferInfo;
use monarr_core::TransferSource;
use monarr_core::TransferState;
use serde::Deserialize;
use serde::Serialize;
use serde_json::json;
use serde_json::Value;
use std::collections::HashMap;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::Mutex;

#[derive(Debug, Deserialize)]
pub(crate) struct SearchParams {
    q: Option<String>,
    imdb_id: Option<String>,
    limit: Option<usize>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct AddTransferBody {
    magnet: Option<String>,
    torrent_base64: Option<String>,
    nzb_base64: Option<String>,
    save_path: Option<String>,
    download_path: Option<String>,
    use_download_path: Option<bool>,
    category: Option<String>,
    tags: Option<Value>,
    auto_tmm: Option<bool>,
    content_layout: Option<String>,
    stop_condition: Option<String>,
    skip_hash_check: Option<bool>,
    #[serde(alias = "stopped")]
    paused: Option<bool>,
    sequential_download: Option<bool>,
    first_last_piece_prio: Option<bool>,
    ratio_limit: Option<f64>,
    seeding_time_limit_mins: Option<i64>,
    inactive_seeding_time_limit_mins: Option<i64>,
    share_limit_action: Option<String>,
    share_limits_mode: Option<String>,
    forced: Option<bool>,
    downloader: Option<String>,
    dl_limit_bps: Option<i64>,
    up_limit_bps: Option<i64>,
    rename: Option<String>,
    #[serde(alias = "addToTopOfQueue")]
    add_to_top_of_queue: Option<bool>,
    instance_id: Option<String>,
    preferred_backend: Option<monarr_core::TransferBackendKind>,
    preferred_backend_name: Option<String>,
    tracker_hint: Option<String>,
    initial_file_priorities:
        Option<std::collections::BTreeMap<usize, monarr_core::TransferFilePriority>>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ControlTransferBody {
    action: String,
    delete_policy: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct PruneBody {
    pub(crate) dry_run: Option<bool>,
    #[serde(alias = "policy")]
    pub(crate) delete_policy: Option<String>,
    #[serde(default, alias = "hashes")]
    pub(crate) info_hashes: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct GuardianHistoryParams {
    limit: Option<usize>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct TransfersParams {
    q: Option<String>,
    category: Option<String>,
    tag: Option<String>,
    state: Option<String>,
    instance_id: Option<String>,
    offset: Option<usize>,
    limit: Option<usize>,
}

const MAX_CACHED_SEARCH_URLS: usize = 2048;

struct SearchUrlCache {
    map: HashMap<String, String>,
    order: VecDeque<String>,
}

impl SearchUrlCache {
    fn new() -> Self {
        Self {
            map: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    fn insert(&mut self, key: String, real_url: String) {
        if !self.map.contains_key(&key) {
            if self.order.len() >= MAX_CACHED_SEARCH_URLS {
                if let Some(oldest) = self.order.pop_front() {
                    self.map.remove(&oldest);
                }
            }
            self.order.push_back(key.clone());
        }
        self.map.insert(key, real_url);
    }
}

static SEARCH_URL_CACHE: LazyLock<Mutex<SearchUrlCache>> =
    LazyLock::new(|| Mutex::new(SearchUrlCache::new()));

pub(crate) fn cache_and_redact_search_urls(val: &mut Value) {
    match val {
        Value::Object(map) => {
            if let Some(dl_val) = map.get("download_url").and_then(|v| v.as_str()) {
                let raw = dl_val.to_string();
                let redacted = redact_url_secrets(&raw);
                if redacted != raw {
                    let indexer_id = map.get("indexer_id").and_then(|v| v.as_str()).unwrap_or("");
                    let id = map.get("id").and_then(|v| v.as_str()).unwrap_or("");
                    let mut cache = SEARCH_URL_CACHE.lock().unwrap_or_else(|e| e.into_inner());
                    if !id.is_empty() {
                        cache.insert(format!("cand:{indexer_id}:{id}"), raw.clone());
                    }
                    cache.insert(format!("redacted:{redacted}"), raw);
                    map.insert("download_url".to_string(), Value::String(redacted));
                }
            }
            for child in map.values_mut() {
                cache_and_redact_search_urls(child);
            }
        }
        Value::Array(arr) => {
            for item in arr {
                cache_and_redact_search_urls(item);
            }
        }
        _ => {}
    }
}

pub(crate) fn resolve_cached_search_url(body: &mut Value) {
    let Some(cand) = body.get_mut("candidate").and_then(|v| v.as_object_mut()) else {
        return;
    };
    let current_dl = cand
        .get("download_url")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if !current_dl.contains("REDACTED") && !current_dl.is_empty() {
        return;
    }
    let indexer_id = cand
        .get("indexer_id")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let id = cand.get("id").and_then(|v| v.as_str()).unwrap_or("");
    let cache = SEARCH_URL_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let resolved = (!id.is_empty())
        .then(|| cache.map.get(&format!("cand:{indexer_id}:{id}")))
        .flatten()
        .or_else(|| cache.map.get(&format!("redacted:{current_dl}")))
        .cloned();
    if let Some(real_url) = resolved {
        cand.insert("download_url".to_string(), Value::String(real_url));
    }
}

fn transfer_state_str(s: TransferState) -> &'static str {
    match s {
        TransferState::Queued => "queued",
        TransferState::FetchingMetadata => "fetching_metadata",
        TransferState::Checking => "checking",
        TransferState::Downloading => "downloading",
        TransferState::Seeding => "seeding",
        TransferState::Paused => "paused",
        TransferState::Completed => "completed",
        TransferState::Error => "error",
    }
}

pub(crate) async fn api_indexers_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.list_indexers().await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_indexers_presets(
    State(st): State<WebAppState>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.indexer_presets().await)
}

pub(crate) async fn api_indexers_upsert(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let payload: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return json_err(StatusCode::BAD_REQUEST, format!("invalid json body: {e}")),
    };
    json_control_result(st.control.upsert_native_indexer(payload).await)
}

pub(crate) async fn api_indexers_delete(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.delete_native_indexer(&id).await)
}

pub(crate) async fn api_indexers_sync(
    State(st): State<WebAppState>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.sync_indexers().await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_indexer_test(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.test_indexer(&id).await {
        Ok(msg) => Json(json!({ "ok": true, "message": msg })).into_response(),
        Err(e)
            if matches!(e, MonarrError::NotFound(_) | MonarrError::Policy(_))
                || e.is_module_unavailable() =>
        {
            monarr_err_response(&e)
        }
        Err(e) => Json(json!({ "ok": false, "error": e.to_string() })).into_response(),
    }
}

pub(crate) async fn api_search(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(p): Query<SearchParams>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let query = SearchQuery {
        text: p.q,
        imdb_id: p.imdb_id,
        limit: p.limit.or(Some(50)),
        ..Default::default()
    };
    match st.control.search_indexers(query).await {
        Ok(mut v) => {
            cache_and_redact_search_urls(&mut v);
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_transfers_list(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(p): Query<TransfersParams>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let q_needle =
        p.q.as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_ascii_lowercase);
    let cat_needle = p
        .category
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);
    let tag_needle = p
        .tag
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);
    let state_needle = p
        .state
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);
    let instance_needle = p
        .instance_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);
    let has_filters = q_needle.is_some()
        || cat_needle.is_some()
        || tag_needle.is_some()
        || state_needle.is_some()
        || instance_needle.is_some();
    let has_paging = p.offset.is_some() || p.limit.is_some();

    if !has_filters && !has_paging {
        return match cache.get_transfers_full_json(&st).await {
            Ok(bytes) => bytes_json_response((*bytes).clone()),
            Err(e) => monarr_err_response(&e),
        };
    }

    let list = match cache.get_transfers(&st).await {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };

    let matched: Vec<&TransferInfo> = list
        .iter()
        .filter(|t| {
            if let Some(ref q) = q_needle {
                let name_match = t.name.to_ascii_lowercase().contains(q);
                let hash_match = t.info_hash.to_ascii_lowercase().contains(q);
                let tracker_match = t
                    .tracker_domain
                    .as_deref()
                    .is_some_and(|d| d.to_ascii_lowercase().contains(q));
                if !(name_match || hash_match || tracker_match) {
                    return false;
                }
            }
            if let Some(ref cat) = cat_needle {
                if t.category
                    .as_deref()
                    .is_none_or(|c| c.to_ascii_lowercase() != *cat)
                {
                    return false;
                }
            }
            if let Some(ref tag) = tag_needle {
                if !t.tags.iter().any(|tg| tg.to_ascii_lowercase() == *tag) {
                    return false;
                }
            }
            if let Some(ref st_f) = state_needle {
                if transfer_state_str(t.state) != st_f {
                    return false;
                }
            }
            if let Some(ref inst_f) = instance_needle {
                if t.instance_id.to_ascii_lowercase() != *inst_f {
                    return false;
                }
            }
            true
        })
        .collect();

    let total = matched.len();
    let clamped_limit = p.limit.map(|lim| lim.clamp(1, 500));
    #[derive(Serialize)]
    struct TransfersSlicePayload<'a> {
        transfers: Vec<&'a TransferInfo>,
        total: usize,
        #[serde(skip_serializing_if = "Option::is_none")]
        offset: Option<usize>,
        #[serde(skip_serializing_if = "Option::is_none")]
        limit: Option<usize>,
    }

    if has_paging {
        let offset = p.offset.unwrap_or(0);
        let iter = matched.into_iter().skip(offset);
        let paged: Vec<&TransferInfo> = match clamped_limit {
            Some(lim) => iter.take(lim).collect(),
            None => iter.collect(),
        };
        Json(TransfersSlicePayload {
            transfers: paged,
            total,
            offset: Some(offset),
            limit: clamped_limit,
        })
        .into_response()
    } else {
        Json(TransfersSlicePayload {
            transfers: matched,
            total,
            offset: None,
            limit: None,
        })
        .into_response()
    }
}

pub(crate) async fn api_transfer_add(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Json(body): Json<AddTransferBody>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let source = if let Some(b64) = body.torrent_base64 {
        match base64::Engine::decode(&base64::engine::general_purpose::STANDARD, b64.trim()) {
            Ok(bytes) => TransferSource::TorrentBytes(bytes),
            Err(e) => {
                return json_err(
                    StatusCode::BAD_REQUEST,
                    format!("invalid 'torrent_base64': {e}"),
                );
            }
        }
    } else if let Some(b64) = body.nzb_base64 {
        match base64::Engine::decode(&base64::engine::general_purpose::STANDARD, b64.trim()) {
            Ok(bytes) => TransferSource::NzbBytes(bytes),
            Err(e) => {
                return json_err(
                    StatusCode::BAD_REQUEST,
                    format!("invalid 'nzb_base64': {e}"),
                );
            }
        }
    } else if let Some(magnet) = body.magnet {
        TransferSource::Magnet(magnet)
    } else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "missing 'magnet', 'torrent_base64', or 'nzb_base64'",
        );
    };

    let parse_opt_path = |raw: Option<String>,
                          field: &str|
     -> std::result::Result<Option<std::path::PathBuf>, Response> {
        let Some(val) = raw else { return Ok(None) };
        if val.contains('\0') {
            return Err(json_err(
                StatusCode::BAD_REQUEST,
                format!("'{field}' contains forbidden NUL byte"),
            ));
        }
        let trimmed = val.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        if trimmed.chars().any(|c| c.is_control()) {
            return Err(json_err(
                StatusCode::BAD_REQUEST,
                format!("'{field}' contains forbidden control characters"),
            ));
        }
        if std::path::Path::new(trimmed)
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return Err(json_err(
                StatusCode::BAD_REQUEST,
                format!("'{field}' cannot contain '..' traversal segments"),
            ));
        }
        Ok(Some(std::path::PathBuf::from(trimmed)))
    };

    let save_path = match parse_opt_path(body.save_path, "save_path") {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let download_path = match parse_opt_path(body.download_path, "download_path") {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let content_layout = match body.content_layout.as_deref().map(str::trim) {
        Some(raw) if !raw.is_empty() => match monarr_core::TransferContentLayout::parse(raw) {
            Some(cl) => Some(cl),
            None => {
                return json_err(
                    StatusCode::BAD_REQUEST,
                    format!(
                        "invalid 'content_layout' '{raw}'; expected Original, Subfolder, or NoSubfolder"
                    ),
                );
            }
        },
        _ => None,
    };
    let tags = match body.tags {
        Some(Value::Array(arr)) => arr
            .into_iter()
            .filter_map(|v| v.as_str().map(|s| s.trim().to_string()))
            .filter(|s| !s.is_empty())
            .collect(),
        Some(Value::String(s)) => s
            .split(',')
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
            .collect(),
        Some(Value::Null) | None => vec!["web".into()],
        Some(_) => {
            return json_err(
                StatusCode::BAD_REQUEST,
                "'tags' must be an array of strings or comma-separated string",
            );
        }
    };
    let clean_opt =
        |opt: Option<String>| opt.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    let share_limits_mode = match clean_opt(body.share_limits_mode) {
        Some(m) if monarr_core::is_valid_share_limits_mode(&m) => Some(m),
        Some(m) => {
            return json_err(
                StatusCode::BAD_REQUEST,
                format!(
                    "invalid 'share_limits_mode' '{m}'; expected Default, MatchAny, or MatchAll"
                ),
            );
        }
        None => None,
    };
    let share_limit_action = match clean_opt(body.share_limit_action) {
        Some(a) if monarr_core::is_valid_share_limit_action(&a) => Some(a),
        Some(a) => {
            return json_err(
                StatusCode::BAD_REQUEST,
                format!(
                    "invalid 'share_limit_action' '{a}'; expected Default, Stop, Remove, RemoveWithContent, or EnableSuperSeeding"
                ),
            );
        }
        None => None,
    };
    let add_opts = monarr_core::QbitAddOptions {
        share_limits_mode,
        forced: body.forced,
        downloader: clean_opt(body.downloader),
    };
    let req = AddTransferRequest {
        source,
        save_path,
        category: clean_opt(body.category),
        tags,
        paused: body.paused.unwrap_or(false),
        skip_hash_check: body.skip_hash_check.unwrap_or(false),
        preferred_backend: body.preferred_backend,
        tracker_hint: clean_opt(body.tracker_hint),
        auto_tmm: body.auto_tmm,
        content_layout,
        preferred_backend_name: clean_opt(body.preferred_backend_name),
        initial_file_priorities: body.initial_file_priorities,
        ratio_limit: body.ratio_limit,
        seeding_time_limit_mins: body.seeding_time_limit_mins,
        download_path,
        use_download_path: body.use_download_path,
        stop_condition: clean_opt(body.stop_condition),
        sequential_download: body.sequential_download,
        first_last_piece_prio: body.first_last_piece_prio,
        inactive_seeding_time_limit_mins: body.inactive_seeding_time_limit_mins,
        share_limit_action,
        dl_limit_bps: body.dl_limit_bps,
        up_limit_bps: body.up_limit_bps,
        rename: clean_opt(body.rename),
        add_to_top_of_queue: body.add_to_top_of_queue,
        instance_id: clean_opt(body.instance_id),
    };
    let add_res = if add_opts != monarr_core::QbitAddOptions::default() {
        st.control.add_transfer_with_options(req, add_opts).await
    } else {
        st.control.add_transfer(req).await
    };
    match add_res {
        Ok(info) => {
            cache.invalidate_transfers().await;
            (StatusCode::CREATED, Json(info)).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_transfer_control(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(hash): AxumPath<String>,
    Json(body): Json<ControlTransferBody>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let action = match body.action.as_str() {
        "pause" => TransferAction::Pause,
        "resume" => TransferAction::Resume,
        "recheck" => TransferAction::Recheck,
        "remove" => TransferAction::Remove,
        other => return json_err(StatusCode::BAD_REQUEST, format!("unknown action '{other}'")),
    };
    let policy = match body.delete_policy.as_deref() {
        Some("torrent_only") => DeletePolicy::TorrentOnly,
        Some("force_delete") => DeletePolicy::ForceDelete,
        _ => DeletePolicy::SafeHardlink,
    };
    match st.control.control_transfer(&hash, action, policy).await {
        Ok(()) => {
            cache.invalidate_transfers().await;
            Json(json!({ "ok": true })).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_transfer_inspect(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(hash): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    if hash.starts_with("bt-") {
        return transfer_ops::native_bt_gone_response();
    }
    match st.control.inspect_transfer(&hash).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_transfer_tune(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(hash): AxumPath<String>,
    Json(patch): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.tune_transfer(&hash, patch).await {
        Ok(v) => {
            cache.invalidate_transfers().await;
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_transfer_location(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(hash): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let Some(path) = body
        .get("location")
        .or_else(|| body.get("path"))
        .and_then(|v| v.as_str())
    else {
        return json_err(StatusCode::BAD_REQUEST, "missing 'location'");
    };
    match st.control.set_transfer_location(&hash, path).await {
        Ok(v) => {
            cache.invalidate_transfers().await;
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_transfer_file_priority(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(hash): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let file_ids: Vec<usize> = body
        .get("file_ids")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default();
    let Some(prio) = body
        .get("priority")
        .and_then(|v| v.as_u64())
        .and_then(|n| u8::try_from(n).ok())
    else {
        return json_err(StatusCode::BAD_REQUEST, "missing or invalid 'priority'");
    };
    match st
        .control
        .set_transfer_file_priority(&hash, file_ids, prio)
        .await
    {
        Ok(v) => {
            cache.invalidate_transfers().await;
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_transfer_bindings(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(hash): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.bind_transfer_files(&hash, body).await {
        Ok(v) => {
            cache.invalidate_transfers().await;
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_library_node_priority(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath((id, node_id)): AxumPath<(String, String)>,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let Some(prio) = body
        .get("priority")
        .and_then(monarr_core::TransferFilePriority::from_json_value)
    else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "missing or invalid 'priority' (expected 0/1/6/7 or skip/normal/high/maximal)",
        );
    };
    match st
        .control
        .set_library_node_priority(&id, &node_id, prio.as_u8())
        .await
    {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_transfer_trackers(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(hash): AxumPath<String>,
    Json(mut body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let Some(obj) = body.as_object_mut() else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "tracker edit payload must be a JSON object",
        );
    };
    let validate_tier = |val: &Value, field: &str| -> std::result::Result<Option<i32>, Response> {
        if val.is_null() {
            return Ok(None);
        }
        let Some(raw) = val.as_i64() else {
            return Err(json_err(
                StatusCode::BAD_REQUEST,
                format!("'{field}' must be a non-negative integer"),
            ));
        };
        if raw < 0 || raw > i64::from(i32::MAX) {
            return Err(json_err(
                StatusCode::BAD_REQUEST,
                format!("'{field}' must be between 0 and {}", i32::MAX),
            ));
        }
        Ok(Some(raw as i32))
    };
    let top_tier = match obj.get("tier") {
        Some(v) => match validate_tier(v, "tier") {
            Ok(t) => t,
            Err(resp) => return resp,
        },
        None => None,
    };
    if let Some(replace_obj) = obj.get_mut("replace").and_then(Value::as_object_mut) {
        if let Some(v) = replace_obj.get("tier") {
            if let Err(resp) = validate_tier(v, "replace.tier") {
                return resp;
            }
        } else if let Some(t) = top_tier {
            replace_obj.insert("tier".to_string(), json!(t));
        }
    }
    match st.control.edit_transfer_trackers(&hash, body).await {
        Ok(mut v) => {
            cache.invalidate_transfers().await;
            monarr_core::secret::redact_json_secrets(&mut v);
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_transfer_ban_peers(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let peers: Vec<String> = body
        .get("peers")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default();
    match st.control.ban_transfer_peers(peers).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

fn is_router_no_limits_backend_err(e: &MonarrError) -> bool {
    matches!(
        e,
        MonarrError::Transfer { backend, message }
            if backend == "router"
                && message.contains("no transfer backend supports global speed limits")
    )
}

pub(crate) async fn api_transfer_limits_get(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<transfer_ops::InstanceQuery>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let instance_id = q
        .instance_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    match st
        .control
        .transfer_global_limits_for_instance(instance_id, None)
        .await
    {
        Ok(v) => Json(v).into_response(),
        Err(e) if instance_id.is_none() && is_router_no_limits_backend_err(&e) => {
            // Only degrade cleanly to 200 {supported: false} when no limits-capable
            // backend (qBittorrent) is registered (e.g. fresh zero-client install or
            // Usenet-only setup). Preserve 502 when a configured qBit backend is down.
            let no_limits_backend_configured = st
                .control
                .transfer_routing_status()
                .await
                .ok()
                .and_then(|v| {
                    v.get("registered_backends")
                        .and_then(Value::as_array)
                        .cloned()
                })
                .is_some_and(|backends| {
                    !backends.iter().any(|b| {
                        b.as_str()
                            .is_some_and(|s| s.eq_ignore_ascii_case("qbittorrent"))
                    })
                });
            if no_limits_backend_configured {
                Json(json!({
                    "supported": false,
                    "instance_id": "",
                    "download_limit_bps": 0,
                    "upload_limit_bps": 0,
                    "alt_speed_enabled": false,
                    "current_dl_rate_bps": 0,
                    "current_ul_rate_bps": 0,
                }))
                .into_response()
            } else {
                monarr_err_response(&e)
            }
        }
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_transfer_limits_set(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Query(q): Query<transfer_ops::InstanceQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let instance_id = q
        .instance_id
        .as_deref()
        .or_else(|| body.get("instance_id").and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    match st
        .control
        .transfer_global_limits_for_instance(instance_id.as_deref(), Some(body))
        .await
    {
        Ok(v) => {
            cache.invalidate_transfers().await;
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_transfer_routing_get(
    State(st): State<WebAppState>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.transfer_routing_status().await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_transfer_diagnose(
    State(st): State<WebAppState>,
    AxumPath(hash): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.diagnose_transfer(&hash).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_transfer_routing_set(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.update_transfer_route(body).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_transfer_migrate(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.migrate_transfers(body).await {
        Ok(v) => {
            cache.invalidate_transfers().await;
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_guardian_audit(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match cache.get_guardian_audit_json(&st).await {
        Ok(bytes) => bytes_json_response((*bytes).clone()),
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_guardian_prune(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    Json(body): Json<PruneBody>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    if let Some(ref hashes) = body.info_hashes {
        if hashes.is_empty() || hashes.iter().all(|h| h.trim().is_empty()) {
            return json_err(
                StatusCode::BAD_REQUEST,
                "info_hashes must contain at least one non-empty hash when specified",
            );
        }
    }
    let policy = body.delete_policy.as_deref().map(|s| match s {
        "torrent_only" => DeletePolicy::TorrentOnly,
        "force_delete" => DeletePolicy::ForceDelete,
        _ => DeletePolicy::SafeHardlink,
    });
    let dry_run = body.dry_run.unwrap_or(true);
    match st
        .control
        .guardian_prune_selected(Some(dry_run), policy, body.info_hashes)
        .await
    {
        Ok(v) => {
            if !dry_run {
                cache.invalidate_guardian_and_transfers().await;
            }
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_guardian_history(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Query(q): Query<GuardianHistoryParams>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let limit = q.limit.unwrap_or(50).clamp(1, 200);
    json_control_result(st.control.guardian_history(limit).await)
}

pub(crate) async fn api_guardian_btn_account(
    State(st): State<WebAppState>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.guardian_btn_account().await)
}

pub(crate) async fn api_guardian_btn_sync(
    State(st): State<WebAppState>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.guardian_btn_sync().await)
}

pub(crate) async fn api_guardian_btn_intel(
    State(st): State<WebAppState>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.guardian_btn_intel().await)
}

pub(crate) async fn api_crossseed_btn_hashes(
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
    json_control_result(st.control.crossseed_btn_hashes(payload).await)
}

pub(crate) async fn api_transfer_blocklist(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(hash): AxumPath<String>,
    body: axum::body::Bytes,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let payload = match parse_optional_json_body(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let reason = payload
        .get("reason")
        .and_then(|v| v.as_str())
        .unwrap_or("operator blocklisted");
    match st.control.blocklist_transfer(&hash, reason).await {
        Ok(v) => {
            cache.invalidate_transfers().await;
            Json(v).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_racer_status(
    State(st): State<WebAppState>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.racer_status().await {
        Ok(v) => Json(v).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_racer_filters_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.list_racer_filters().await)
}

pub(crate) async fn api_racer_filter_upsert(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.upsert_racer_filter(body).await)
}

pub(crate) async fn api_racer_filter_delete(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.delete_racer_filter(&id).await)
}
