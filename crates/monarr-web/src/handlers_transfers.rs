//! Transfer, indexer, search URL cache, guardian, cross-seed, and racer REST handlers.

use crate::cache::QueueRow;
use crate::middleware::{
    bytes_json_response, check_auth, json_control_result, json_err, monarr_err_response,
    parse_optional_json_body, INTERNAL_LAN_BYPASS_HEADER, LAN_BYPASS_NONCE,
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
pub(crate) use monarr_kernel::control::GuardianPruneRequest as PruneBody;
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
    attempt: Option<monarr_core::TransferAttemptRef>,
    action: String,
    delete_policy: Option<String>,
    dry_run: Option<bool>,
    instance_id: Option<String>,
    review_digest: Option<String>,
    policy_digest: Option<String>,
}

/// Derives a canonical, non-forgery server-side principal identifier from verified HTTP auth headers.
pub(crate) fn derive_web_principal(
    cfg: &monarr_core::config::WebConfig,
    headers: &HeaderMap,
) -> String {
    if let Some(auth_hdr) = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    {
        if let Some(tok) = auth_hdr.strip_prefix("Bearer ").map(str::trim) {
            if !tok.is_empty() {
                return monarr_core::principal_from_secret("bearer", tok);
            }
        }
    }
    if headers
        .get(crate::auth::INTERNAL_SESSION_AUTH_HEADER)
        .and_then(|v| v.to_str().ok())
        == Some(crate::auth::SESSION_AUTH_NONCE.as_str())
    {
        if let Some(sess_tok) = crate::auth::extract_session_cookie(headers) {
            return monarr_core::principal_from_secret("session", &sess_tok);
        }
        return "session:verified".to_string();
    }
    if cfg.auth_bypass_local_lan
        && headers
            .get(INTERNAL_LAN_BYPASS_HEADER)
            .and_then(|v| v.to_str().ok())
            == Some(LAN_BYPASS_NONCE.as_str())
    {
        return "lan:local".to_string();
    }
    if cfg.auth_token.as_ref().is_none_or(|t| t.is_empty()) {
        return "local-default".to_string();
    }
    "authenticated:web".to_string()
}

pub(crate) fn review_conflict_or_err(err: &MonarrError) -> Response {
    if let MonarrError::Policy(msg) = err {
        let low = msg.to_ascii_lowercase();
        if low.contains("pause this incomplete transfer") {
            return (
                StatusCode::FORBIDDEN,
                Json(json!({ "error": msg, "code": "pause_required" })),
            )
                .into_response();
        }
        if low.contains("review_digest")
            || low.contains("policy_digest")
            || low.contains("principal")
            || low.contains("consumed")
            || low.contains("expired")
            || low.contains("drifted")
            || low.contains("re-preview")
            || low.contains("preview required")
            || low.contains("operation scope")
        {
            return (
                StatusCode::CONFLICT,
                Json(json!({ "error": msg, "code": "stale_review" })),
            )
                .into_response();
        }
    }
    monarr_err_response(err)
}

#[derive(Debug, Deserialize)]
pub(crate) struct GuardianHistoryParams {
    limit: Option<usize>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct TransfersParams {
    #[serde(default)]
    summary: bool,
    #[serde(default)]
    attention: bool,
    /// With `attention`, add library titles, posters, progress and what is arriving.
    #[serde(default)]
    frames: bool,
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
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    if query.get("view").is_some_and(|view| view == "settings") {
        let mut response = json_control_result(st.control.list_indexers_for_settings().await);
        response.headers_mut().insert(
            axum::http::header::CACHE_CONTROL,
            axum::http::HeaderValue::from_static("private, no-store"),
        );
        return response;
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
    match st.control.test_indexer_for_settings(&id).await {
        Ok(msg) => Json(json!({ "ok": true, "message": msg })).into_response(),
        Err(e)
            if matches!(e, MonarrError::NotFound(_) | MonarrError::Policy(_))
                || e.is_module_unavailable() =>
        {
            monarr_err_response(&e)
        }
        Err(e) => {
            let safe = monarr_core::secret::redact_audit_detail(&e.to_string());
            (
                StatusCode::BAD_GATEWAY,
                Json(json!({ "ok": false, "error": safe })),
            )
                .into_response()
        }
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

#[derive(Deserialize)]
pub(crate) struct BadgeParams {
    scope: Option<crate::cache::BadgeScope>,
}

pub(crate) async fn api_transfer_badges(
    Query(params): Query<BadgeParams>,
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match cache.get_transfer_badges_json(&st, params.scope).await {
        Ok(bytes) => bytes_json_response((*bytes).clone()),
        Err(e) => monarr_err_response(&e),
    }
}

// Use only the cached queue snapshot. Client error text can contain paths or URLs.
fn attention_row(t: &TransferInfo, stalled: bool) -> Value {
    let mut row = json!({
        "name": t.name, "info_hash": t.info_hash, "backend": t.backend,
        "state": if t.state == TransferState::Error { "Error" } else { "Stalled" }
    });
    if t.client_state
        .as_deref()
        .is_some_and(|s| s.eq_ignore_ascii_case("missingFiles"))
    {
        row["missing_files"] = json!(true);
    }
    if t.has_tracker_error == Some(true) || t.has_other_announce_error == Some(true) {
        row["tracker_error"] = json!(true);
    }
    if stalled {
        for (key, count) in [("num_seeds", t.num_seeds), ("num_leechs", t.num_leechs)] {
            if let Some(n) = count.filter(|&n| n >= 0) {
                row[key] = json!(n);
            }
        }
    }
    row
}

const MAX_ARRIVING: usize = 12;

/// qBittorrent reports 100 days when it cannot estimate a finish.
fn finish_estimate(t: &TransferInfo) -> Option<i64> {
    t.eta_secs.filter(|secs| (1..8_640_000).contains(secs))
}

/// The part of a series that a release covers, such as `S03E04` or `Season 3`.
fn release_part(name: &str) -> Option<String> {
    let parsed = monarr_scoring::parse_episode_title(name);
    let &[season] = parsed.season_numbers.as_slice() else {
        return None;
    };
    Some(match parsed.episode_numbers.as_slice() {
        [] => format!("Season {season}"),
        [one] => format!("S{season:02}E{one:02}"),
        [first, .., last] => format!("S{season:02}E{first:02}\u{2013}E{last:02}"),
    })
}

/// Show what a transfer is and how much of it is here. The picture is optional:
/// a failed lookup must not hide a fault.
async fn add_frames(st: &WebAppState, summary: &mut Value, mut arriving: Vec<&TransferInfo>) {
    let total = arriving.len();
    arriving.sort_by(|a, b| {
        let soonest = |t: &TransferInfo| finish_estimate(t).unwrap_or(i64::MAX);
        soonest(a)
            .cmp(&soonest(b))
            .then(b.progress.total_cmp(&a.progress))
    });
    let mut coming: Vec<Value> = arriving
        .into_iter()
        .take(MAX_ARRIVING)
        .map(|t| {
            json!({
                "name": t.name, "info_hash": t.info_hash, "backend": t.backend,
                "progress": t.progress, "eta_secs": finish_estimate(t),
            })
        })
        .collect();
    let mut faults = summary["attention"]
        .as_array_mut()
        .map(std::mem::take)
        .unwrap_or_default();
    let hashes: Vec<String> = faults
        .iter()
        .chain(&coming)
        .filter_map(|row| row["info_hash"].as_str().map(str::to_owned))
        .collect();
    let titles = st
        .control
        .transfer_titles(&hashes)
        .await
        .unwrap_or_default();
    for (is_fault, row) in faults
        .iter_mut()
        .map(|r| (true, r))
        .chain(coming.iter_mut().map(|r| (false, r)))
    {
        let Some(title) = row["info_hash"].as_str().and_then(|hash| titles.get(hash)) else {
            continue;
        };
        let part = row["name"].as_str().and_then(release_part);
        for key in ["title", "poster_url"] {
            if let Some(value) = title.get(key) {
                row[key] = value.clone();
            }
        }
        if is_fault {
            for key in [
                "item_id",
                "item_kind",
                "search_node_id",
                "search_node_kind",
                "special_episode",
                "blocklisted",
            ] {
                if let Some(value) = title.get(key) {
                    row[key] = value.clone();
                }
            }
        }
        if let Some(part) = part {
            row["part"] = json!(part);
        }
    }
    summary["attention"] = json!(faults);
    summary["arriving"] = json!(coming);
    summary["arriving_total"] = json!(total);
    crate::handlers_media::sanitize_unsigned_artwork_urls(summary);
}

/// One transfer on the wall. Values a page can assume are left out.
#[derive(Serialize)]
struct WallRow<'a> {
    info_hash: &'a str,
    /// Position in `titles`. Without one, `name` says what this is.
    #[serde(skip_serializing_if = "Option::is_none")]
    title: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    part: Option<String>,
    state: &'static str,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    stalled: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    missing_files: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    importing: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    progress: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    eta_secs: Option<i64>,
    total_bytes: u64,
    added_at: i64,
    seed_time_secs: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    tracker: Option<&'a str>,
}

/// Everything the wall of transfers draws, in one small answer.
pub(crate) async fn api_transfers_wall(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let list = match cache.get_transfers(&st).await {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };
    // Names and pictures are extra. Without them the transfers still show.
    let library = st.control.transfer_library().await.unwrap_or_default();
    let client_is = |t: &TransferInfo, state: &str| {
        t.client_state
            .as_deref()
            .is_some_and(|s| s.eq_ignore_ascii_case(state))
    };
    let rows: Vec<WallRow<'_>> = list
        .iter()
        .map(|t| {
            let title = library
                .links
                .get(&t.info_hash.trim().to_ascii_lowercase())
                .copied();
            WallRow {
                info_hash: &t.info_hash,
                title,
                name: title.is_none().then_some(t.name.as_str()),
                part: title.and_then(|_| release_part(&t.name)),
                state: transfer_state_str(t.state),
                stalled: client_is(t, "stalledDL"),
                missing_files: client_is(t, "missingFiles"),
                importing: t.monarr_import_pending,
                progress: (t.progress < 1.0).then_some(t.progress),
                eta_secs: (t.progress < 1.0).then(|| finish_estimate(t)).flatten(),
                total_bytes: t.total_bytes,
                added_at: t.added_at.timestamp(),
                seed_time_secs: t.seed_time_secs,
                tracker: t.tracker_domain.as_deref(),
            }
        })
        .collect();
    let mut library_part = json!({
        "titles": library.titles,
        "sheet": library.sheet_url.map(|url| json!({
            "url": url, "columns": library.sheet_columns,
        })),
    });
    crate::handlers_media::sanitize_unsigned_artwork_urls(&mut library_part);
    library_part["transfers"] = json!(rows);
    Json(library_part).into_response()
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

    if !p.summary && !has_filters && !has_paging {
        return match cache.get_transfers_full_json(&st).await {
            Ok(bytes) => bytes_json_response((*bytes).clone()),
            Err(e) => monarr_err_response(&e),
        };
    }

    let list = match cache.get_transfers(&st).await {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };

    let matched = list.iter().filter(|t| {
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
    });

    if p.summary {
        let (mut total, mut active) = (0usize, 0usize);
        let (mut dl, mut ul) = (0u64, 0u64);
        let mut attention = Vec::new();
        let mut arriving = Vec::new();
        let mut blocked = 0;
        // Count the visible rows before capping the Home previews. Client
        // health comes from the existing status probe, never inferred from
        // the number of stalled transfers.
        let mut clients = std::collections::BTreeMap::new();
        for t in matched {
            if p.attention {
                let stalled = t
                    .client_state
                    .as_deref()
                    .is_some_and(|v| v.eq_ignore_ascii_case("stalledDL"));
                let fault = t.state == TransferState::Error || stalled;
                if p.frames && !t.instance_id.trim().is_empty() {
                    let counts = clients
                        .entry((t.backend.to_string(), t.instance_id.as_str()))
                        .or_insert((0usize, 0usize));
                    counts.0 += 1;
                    counts.1 += usize::from(fault);
                }
                if fault {
                    blocked += 1;
                    if attention.len() < 3 {
                        let mut row = attention_row(t, stalled);
                        if p.frames {
                            if !t.instance_id.trim().is_empty() {
                                row["instance_id"] = json!(t.instance_id);
                            }
                            row["progress"] = json!(t.progress);
                            if t.is_private {
                                row["is_private"] = json!(true);
                            }
                            if let Some(dom) = t
                                .tracker_domain
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                            {
                                row["tracker_domain"] = json!(dom);
                            }
                        }
                        attention.push(row);
                    }
                } else if p.frames && t.state == TransferState::Downloading && t.progress < 1.0 {
                    arriving.push(t);
                }
            }
            total += 1;
            dl = dl.saturating_add(t.download_rate_bps);
            ul = ul.saturating_add(t.upload_rate_bps);
            if t.download_rate_bps > 0
                || t.upload_rate_bps > 0
                || t.state == TransferState::Downloading
            {
                active += 1;
            }
        }
        let mut summary = json!({
            "total": total, "active": active,
            "download_rate_bps": dl, "upload_rate_bps": ul,
        });
        if p.attention {
            summary["attention"] = json!(attention);
            summary["blocked"] = json!(blocked);
            if p.frames {
                summary["client_counts"] =
                    json!(clients.into_iter().map(|((backend,id),(total,blocked))|
                    json!({"backend":backend,"instance_id":id,"total":total,"blocked":blocked})
                ).collect::<Vec<_>>());
                add_frames(&st, &mut summary, arriving).await;
            }
        }
        return Json(summary).into_response();
    }
    let matched: Vec<&TransferInfo> = matched.collect();
    let total = matched.len();
    let clamped_limit = p.limit.map(|lim| lim.clamp(1, 500));
    #[derive(Serialize)]
    struct TransfersSlicePayload<'a> {
        transfers: Vec<QueueRow<'a>>,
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
            transfers: paged.into_iter().map(QueueRow::from).collect(),
            total,
            offset: Some(offset),
            limit: clamped_limit,
        })
        .into_response()
    } else {
        Json(TransfersSlicePayload {
            transfers: matched.into_iter().map(QueueRow::from).collect(),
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
    if [
        body.torrent_base64.is_some(),
        body.nzb_base64.is_some(),
        body.magnet.is_some(),
    ]
    .into_iter()
    .filter(|v| *v)
    .count()
        != 1
    {
        return json_err(
            StatusCode::BAD_REQUEST,
            "provide exactly one transfer source",
        );
    }
    if body.nzb_base64.is_some() && body.tracker_hint.is_some() {
        return json_err(StatusCode::BAD_REQUEST, "unexpected tracker hint for NZB");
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
            Ok(bytes) if (1..=monarr_core::JSON_NZB_LIMIT).contains(&bytes.len()) => {
                TransferSource::NzbBytes(bytes)
            }
            Ok(_) => return json_err(StatusCode::BAD_REQUEST, "expected an NZB up to 8 MiB"),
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
        Some(a)
            if monarr_core::is_valid_share_limit_action(&a)
                && !matches!(a.as_str(), "Remove" | "RemoveWithContent") =>
        {
            Some(a)
        }
        Some(a) => {
            return json_err(
                StatusCode::BAD_REQUEST,
                format!(
                    "invalid 'share_limit_action' '{a}'; expected Default, Stop, or EnableSuperSeeding"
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
        usenet_binding_id: None,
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

pub(crate) async fn api_usenet_job(
    State(st): State<WebAppState>,
    Extension(crate::EffectiveWebConfig(live)): Extension<crate::EffectiveWebConfig>,
    headers: HeaderMap,
    AxumPath((hash, instance)): AxumPath<(String, String)>,
) -> Response {
    if !check_auth(&live, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.usenet_job(&instance, &hash, None).await)
}

pub(crate) async fn api_usenet_edit(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    Extension(crate::EffectiveWebConfig(live)): Extension<crate::EffectiveWebConfig>,
    headers: HeaderMap,
    AxumPath((hash, instance)): AxumPath<(String, String)>,
    Json(edit): Json<monarr_core::UsenetJobEdit>,
) -> Response {
    if !check_auth(&live, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let result = st.control.usenet_job(&instance, &hash, Some(edit)).await;
    cache.invalidate_transfers().await;
    json_control_result(result)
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
    if action == TransferAction::Remove {
        if let Some(ref owner) = body.attempt {
            if !owner.info_hash.eq_ignore_ascii_case(&hash) {
                return json_err(
                    StatusCode::BAD_REQUEST,
                    "transfer reference does not match path",
                );
            }
        }
        let dry_run = body.dry_run.unwrap_or(true);
        let principal = derive_web_principal(&st.cfg, &headers);
        let instance_id = body
            .instance_id
            .clone()
            .or_else(|| body.attempt.as_ref().map(|a| a.instance_id.clone()));
        let req = json!({
            "hashes": [hash],
            "instance_id": instance_id,
            "action": { "action": "remove", "delete_policy": policy },
            "dry_run": dry_run,
            "principal": principal,
            "attempt": body.attempt,
            "review_digest": body.review_digest,
            "policy_digest": body.policy_digest,
        });
        return match st.control.transfer_batch_control(req).await {
            Ok(v) => {
                if !dry_run {
                    cache.invalidate_guardian_and_transfers().await;
                }
                Json(v).into_response()
            }
            Err(ref e) => review_conflict_or_err(e),
        };
    }
    let result = match body.attempt {
        Some(owner) if !owner.info_hash.eq_ignore_ascii_case(&hash) => {
            return json_err(
                StatusCode::BAD_REQUEST,
                "transfer reference does not match path",
            )
        }
        Some(owner) => {
            st.control
                .control_transfer_attempt(&owner, action, policy)
                .await
        }
        None => st.control.control_transfer(&hash, action, policy).await,
    };
    match result {
        Ok(()) => {
            cache.invalidate_guardian_and_transfers().await;
            Json(json!({ "ok": true })).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_transfer_attempts(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(hash): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.transfer_attempts(&hash).await {
        Ok(attempts) => Json(json!({ "attempts": attempts })).into_response(),
        Err(e) => monarr_err_response(&e),
    }
}

pub(crate) async fn api_transfer_staging_receipts_list(
    State(st): State<WebAppState>,
    headers: HeaderMap,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.list_staging_receipts().await)
}

pub(crate) async fn api_transfer_staging_receipt_restore(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(receipt_id): AxumPath<String>,
    body: axum::body::Bytes,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    if !monarr_core::is_valid_staging_receipt_id(&receipt_id) {
        return json_err(
            StatusCode::BAD_REQUEST,
            "invalid receipt_id: expected basename without path traversal",
        );
    }
    let payload = match crate::parse_optional_json_body(&body) {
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
    match st
        .control
        .restore_staging_receipt(&receipt_id, dry_run)
        .await
    {
        Ok(v) => {
            if !dry_run {
                cache.invalidate_transfers().await;
            }
            Json(v).into_response()
        }
        Err(MonarrError::Storage(msg)) if msg.contains("staging receipt held:") => (
            StatusCode::CONFLICT,
            Json(json!({ "error": msg, "code": "staging_receipt_held" })),
        )
            .into_response(),
        Err(ref e) => monarr_err_response(e),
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
    let Some(raw_path) = body
        .get("location")
        .or_else(|| body.get("path"))
        .and_then(|v| v.as_str())
    else {
        return json_err(StatusCode::BAD_REQUEST, "missing 'location'");
    };
    let path = match crate::transfer_ops::validate_safe_rel_or_abs_path(raw_path, "location") {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    match st.control.set_transfer_location(&hash, &path).await {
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
    let attempts = match st.control.transfer_attempts(&hash).await {
        Ok(a) => a,
        Err(MonarrError::ModuleNotCompiled(_) | MonarrError::ModuleDisabled(_)) => Vec::new(),
        Err(e) => return monarr_err_response(&e),
    };
    if attempts.len() > 1 {
        return Json(
            json!({"cause":"multiple_owners","attempts":attempts,"requires_attempt":true}),
        )
        .into_response();
    }
    match st.control.diagnose_transfer(&hash).await {
        Ok(mut v) => {
            if !attempts.is_empty() && v.is_object() {
                v["attempts"] = json!(attempts);
            }
            Json(v).into_response()
        }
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
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let summary = query.get("summary").is_some_and(|v| v == "true");
    match cache.get_guardian_audit_json(&st, summary).await {
        Ok(bytes) => bytes_json_response(bytes),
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
    if let Err(error) = body.validate_selection() {
        return json_err(StatusCode::BAD_REQUEST, error.to_string());
    }
    let dry_run = body.dry_run.unwrap_or(true);
    let principal = derive_web_principal(&st.cfg, &headers);
    match st
        .control
        .guardian_prune_selected_reviewed(
            Some(dry_run),
            body.delete_policy,
            body.info_hashes,
            &principal,
            body.review_digest.as_deref(),
            body.policy_digest.as_deref(),
        )
        .await
    {
        Ok(v) => {
            if !dry_run {
                cache.invalidate_guardian_and_transfers().await;
            }
            Json(v).into_response()
        }
        Err(ref e) => review_conflict_or_err(e),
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
    json_control_result(st.control.racer_upsert_filter(body).await)
}

pub(crate) async fn api_racer_filter_delete(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.racer_delete_filter(&id).await)
}

#[cfg(test)]
mod w02_handler_tests {
    use crate::build_router;
    use crate::WebAppState;
    use async_trait::async_trait;
    use axum::body::Body;
    use axum::http::{header, Request, StatusCode};
    use monarr_core::config::WebConfig;
    use monarr_core::{
        EventBus, ModuleDescriptor, ModuleId, MonarrError, Result as CoreResult, SecretString,
    };
    use monarr_kernel::ControlPlane;
    use serde_json::{json, Value};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use tower::ServiceExt;

    #[derive(Default)]
    struct W02HandlerControl {
        batch_reqs: Mutex<Vec<Value>>,
        prune_live_calls: AtomicUsize,
        prune_preview_calls: AtomicUsize,
        prune_dry_runs: Mutex<Vec<bool>>,
        audit_calls: AtomicUsize,
        control_calls: AtomicUsize,
    }

    #[async_trait]
    impl ControlPlane for W02HandlerControl {
        async fn status_json(&self) -> CoreResult<Value> {
            Ok(json!({}))
        }
        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            vec![]
        }
        async fn toggle_module(
            &self,
            _id: ModuleId,
            _enabled: bool,
        ) -> CoreResult<ModuleDescriptor> {
            Err(MonarrError::Policy("not used".into()))
        }
        async fn get_redacted_config(&self) -> CoreResult<Value> {
            Ok(json!({}))
        }
        async fn patch_config(&self, _patch: Value) -> CoreResult<Value> {
            Ok(json!({}))
        }
        async fn transfer_attempts(
            &self,
            hash: &str,
        ) -> CoreResult<Vec<monarr_core::TransferAttemptRef>> {
            Ok(vec![monarr_core::TransferAttemptRef {
                job_id: "job-gen2".into(),
                generation: 2,
                instance_id: "qbit".into(),
                driver: monarr_core::TransferBackendKind::Qbittorrent,
                info_hash: hash.to_ascii_lowercase(),
            }])
        }
        async fn transfer_batch_control(&self, req: Value) -> CoreResult<Value> {
            self.batch_reqs.lock().unwrap().push(req.clone());
            let dry_run = req.get("dry_run").and_then(Value::as_bool).unwrap_or(true);
            let principal = req
                .get("principal")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let expected_principal = monarr_core::principal_from_secret("bearer", "test-tok");
            if !dry_run {
                if principal != expected_principal {
                    return Err(MonarrError::Policy(
                        "review_digest belongs to a different principal".into(),
                    ));
                }
                if req.get("review_digest").and_then(Value::as_str) != Some("live-transfer-digest")
                    || req.get("policy_digest").and_then(Value::as_str)
                        != Some("live-policy-digest")
                {
                    return Err(MonarrError::Policy(
                        "review_digest mismatch; re-preview required".into(),
                    ));
                }
            }
            Ok(json!({
                "dry_run": dry_run,
                "review_digest": "live-transfer-digest",
                "policy_digest": "live-policy-digest",
            }))
        }
        async fn control_transfer(
            &self,
            _info_hash: &str,
            _action: monarr_core::TransferAction,
            _delete_policy: monarr_core::DeletePolicy,
        ) -> CoreResult<()> {
            self.control_calls.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
        async fn guardian_audit(&self) -> CoreResult<Value> {
            let n = self.audit_calls.fetch_add(1, Ordering::Relaxed) + 1;
            Ok(json!({ "entries": [], "seq": n }))
        }
        async fn guardian_prune_selected_reviewed(
            &self,
            dry_run: Option<bool>,
            policy: Option<monarr_core::DeletePolicy>,
            info_hashes: Option<Vec<String>>,
            principal: &str,
            review_digest: Option<&str>,
            policy_digest: Option<&str>,
        ) -> CoreResult<Value> {
            let eff_dry = dry_run.unwrap_or(true);
            self.prune_dry_runs.lock().unwrap().push(eff_dry);
            let expected_principal = monarr_core::principal_from_secret("bearer", "test-tok");
            if eff_dry {
                self.prune_preview_calls.fetch_add(1, Ordering::Relaxed);
            } else {
                if principal != expected_principal
                    || review_digest != Some("live-prune-digest")
                    || policy_digest != Some("live-prune-policy")
                {
                    return Err(MonarrError::Policy(
                        "guardian review_digest mismatch or wrong principal; re-preview required"
                            .into(),
                    ));
                }
                self.prune_live_calls.fetch_add(1, Ordering::Relaxed);
            }
            Ok(json!({
                "dry_run": eff_dry,
                "policy_used": policy.unwrap_or(monarr_core::DeletePolicy::SafeHardlink),
                "pruned": info_hashes.unwrap_or_default(),
                "review_digest": "live-prune-digest",
                "policy_digest": "live-prune-policy",
            }))
        }
        async fn retention_queue_execute_reviewed(
            &self,
            dry_run: Option<bool>,
            principal: &str,
            review_digest: Option<&str>,
            policy_digest: Option<&str>,
        ) -> CoreResult<Value> {
            let eff_dry = dry_run.unwrap_or(true);
            let expected_principal = monarr_core::principal_from_secret("bearer", "test-tok");
            if !eff_dry
                && (principal != expected_principal
                    || review_digest != Some("live-ret-digest")
                    || policy_digest != Some("live-ret-policy"))
            {
                return Err(MonarrError::Policy(
                    "retention review_digest mismatch or wrong principal; re-preview required"
                        .into(),
                ));
            }
            Ok(json!({
                "dry_run": eff_dry,
                "review_digest": "live-ret-digest",
                "policy_digest": "live-ret-policy",
            }))
        }
        async fn list_staging_receipts(&self) -> CoreResult<Value> {
            Ok(json!({
                "receipts": [{ "receipt_id": "rm-test-1", "state": "staged" }],
                "count": 1,
            }))
        }
        async fn restore_staging_receipt(
            &self,
            receipt_id: &str,
            dry_run: bool,
        ) -> CoreResult<Value> {
            if receipt_id == "rm-held-1" && !dry_run {
                return Err(MonarrError::Storage(
                    "staging receipt held: original parent identity replaced".into(),
                ));
            }
            Ok(json!({
                "ok": true,
                "dry_run": dry_run,
                "would_restore": dry_run,
                "restored": !dry_run,
                "receipt": { "receipt_id": receipt_id },
            }))
        }
    }

    async fn send_json(app: &axum::Router, uri: &str, body: Value) -> (StatusCode, Value) {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(uri)
                    .header(header::AUTHORIZATION, "Bearer test-tok")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 32 * 1024)
            .await
            .unwrap();
        let json_body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, json_body)
    }

    #[tokio::test]
    async fn w02_handlers_default_preview_and_reject_stale_digests_with_conflict() {
        let ctrl = Arc::new(W02HandlerControl::default());
        let app = build_router(
            WebAppState {
                cfg: WebConfig {
                    auth_token: Some(SecretString::new("test-tok")),
                    ..Default::default()
                },
                control: ctrl.clone(),
                mcp: None,
                events: EventBus::default(),
            },
            None,
        );

        // 1. Omitted dry_run on single transfer remove defaults to preview (dry_run: true).
        let (st1, b1) = send_json(
            &app,
            "/api/v1/transfers/deadbeef/control",
            json!({ "action": "remove" }),
        )
        .await;
        assert_eq!(st1, StatusCode::OK);
        assert_eq!(b1["dry_run"], json!(true));
        {
            let reqs = ctrl.batch_reqs.lock().unwrap();
            assert_eq!(reqs.len(), 1);
            assert_eq!(reqs[0]["dry_run"], json!(true));
            assert_eq!(reqs[0]["hashes"], json!(["deadbeef"]));
        }

        // 2. Stale review_digest on transfer apply returns 409 Conflict with code=stale_review.
        let (st2, b2) = send_json(
            &app,
            "/api/v1/transfers/deadbeef/control",
            json!({
                "action": "remove",
                "dry_run": false,
                "delete_policy": "force_delete",
                "review_digest": "stale-digest"
            }),
        )
        .await;
        assert_eq!(st2, StatusCode::CONFLICT);
        assert_eq!(b2["code"], json!("stale_review"));

        // 3. Omitted dry_run on /api/v1/guardian/prune defaults to preview (dry_run: true).
        let (st3, b3) = send_json(&app, "/api/v1/guardian/prune", json!({})).await;
        assert_eq!(st3, StatusCode::OK);
        assert_eq!(b3["dry_run"], json!(true));
        assert_eq!(ctrl.prune_live_calls.load(Ordering::Relaxed), 0);

        // 4. Stale review_digest on guardian prune apply returns 409 before any live prune executes.
        let (st4, b4) = send_json(
            &app,
            "/api/v1/guardian/prune",
            json!({
                "dry_run": false,
                "info_hashes": ["abc123"],
                "review_digest": "wrong-digest"
            }),
        )
        .await;
        assert_eq!(st4, StatusCode::CONFLICT);
        assert_eq!(b4["code"], json!("stale_review"));
        assert_eq!(ctrl.prune_live_calls.load(Ordering::Relaxed), 0);
        assert_eq!(ctrl.prune_preview_calls.load(Ordering::Relaxed), 1);

        // 5. Valid matching review_digest + policy_digest proceeds to live guardian prune.
        let (st5, b5) = send_json(
            &app,
            "/api/v1/guardian/prune",
            json!({
                "dry_run": false,
                "info_hashes": ["abc123"],
                "review_digest": "live-prune-digest",
                "policy_digest": "live-prune-policy"
            }),
        )
        .await;
        assert_eq!(st5, StatusCode::OK);
        assert_eq!(b5["dry_run"], json!(false));
        assert_eq!(ctrl.prune_live_calls.load(Ordering::Relaxed), 1);

        // 6. Batch transfer remove forwards server-derived principal + digests and maps stale to 409.
        let (st6, b6) = send_json(
            &app,
            "/api/v1/transfers/batch",
            json!({
                "hashes": ["deadbeef"],
                "action": { "action": "remove", "delete_policy": "safe_hardlink" },
                "dry_run": false,
                "principal": "spoofed-client-principal",
                "review_digest": "stale-digest"
            }),
        )
        .await;
        assert_eq!(st6, StatusCode::CONFLICT);
        assert_eq!(b6["code"], json!("stale_review"));
        {
            let reqs = ctrl.batch_reqs.lock().unwrap();
            let last = reqs.last().unwrap();
            assert_eq!(
                last["principal"],
                json!(monarr_core::principal_from_secret("bearer", "test-tok"))
            );
        }

        // 7. Retention queue execute defaults dry_run=true, rejects missing digest with 409, and applies matching receipt.
        let (st7, b7) = send_json(&app, "/api/v1/retention/queue/execute", json!({})).await;
        assert_eq!(st7, StatusCode::OK);
        assert_eq!(b7["dry_run"], json!(true));
        let (st8, b8) = send_json(
            &app,
            "/api/v1/retention/queue/execute",
            json!({ "dry_run": false }),
        )
        .await;
        assert_eq!(st8, StatusCode::CONFLICT);
        assert_eq!(b8["code"], json!("stale_review"));
        let (st9, b9) = send_json(
            &app,
            "/api/v1/retention/queue/execute",
            json!({
                "dry_run": false,
                "review_digest": "live-ret-digest",
                "policy_digest": "live-ret-policy"
            }),
        )
        .await;
        assert_eq!(st9, StatusCode::OK);
        assert_eq!(b9["dry_run"], json!(false));

        // 8. Staging receipt list & restore endpoints: GET list, traversal 400, default dry_run=true, live restore, and held 409.
        let list_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/v1/transfers/staging-receipts")
                    .header(header::AUTHORIZATION, "Bearer test-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(list_resp.status(), StatusCode::OK);
        let list_bytes = axum::body::to_bytes(list_resp.into_body(), 16 * 1024)
            .await
            .unwrap();
        let list_json: Value = serde_json::from_slice(&list_bytes).unwrap();
        assert_eq!(list_json["count"], json!(1));

        for bad_id in ["bad.json", ".hidden", ".."] {
            let (st_bad, _) = send_json(
                &app,
                &format!("/api/v1/transfers/staging-receipts/{bad_id}/restore"),
                json!({}),
            )
            .await;
            assert_eq!(st_bad, StatusCode::BAD_REQUEST, "bad_id={bad_id}");
        }

        let (st_prev, b_prev) = send_json(
            &app,
            "/api/v1/transfers/staging-receipts/rm-test-1/restore",
            json!({}),
        )
        .await;
        assert_eq!(st_prev, StatusCode::OK);
        assert_eq!(b_prev["dry_run"], json!(true));
        assert_eq!(b_prev["would_restore"], json!(true));

        let (st_ok, b_ok) = send_json(
            &app,
            "/api/v1/transfers/staging-receipts/rm-test-1/restore",
            json!({ "dry_run": false }),
        )
        .await;
        assert_eq!(st_ok, StatusCode::OK);
        assert_eq!(b_ok["dry_run"], json!(false));
        assert_eq!(b_ok["restored"], json!(true));

        let (st_held, b_held) = send_json(
            &app,
            "/api/v1/transfers/staging-receipts/rm-held-1/restore",
            json!({ "dry_run": false }),
        )
        .await;
        assert_eq!(st_held, StatusCode::CONFLICT);
        assert_eq!(b_held["code"], json!("staging_receipt_held"));
    }

    #[test]
    fn review_conflict_maps_pause_required_with_clean_message() {
        let msg = "Pause this incomplete transfer before removing it so Monarr can verify partial files safely.";
        let resp = super::review_conflict_or_err(&MonarrError::Policy(msg.into()));
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let bytes = rt
            .block_on(axum::body::to_bytes(resp.into_body(), 4096))
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["code"], json!("pause_required"));
        assert_eq!(body["error"], json!(msg));
        assert!(!body["error"]
            .as_str()
            .unwrap()
            .contains("protocol/policy violation:"));
    }

    #[tokio::test]
    async fn pause_control_invalidates_guardian_audit_cache() {
        let ctrl = Arc::new(W02HandlerControl::default());
        let app = build_router(
            WebAppState {
                cfg: WebConfig {
                    auth_token: Some(SecretString::new("test-tok")),
                    ..Default::default()
                },
                control: ctrl.clone(),
                mcp: None,
                events: EventBus::default(),
            },
            None,
        );

        let get_audit = || async {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("GET")
                        .uri("/api/v1/guardian/audit")
                        .header(header::AUTHORIZATION, "Bearer test-tok")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            let bytes = axum::body::to_bytes(resp.into_body(), 4096).await.unwrap();
            serde_json::from_slice::<Value>(&bytes).unwrap()
        };

        let first = get_audit().await;
        assert_eq!(first["seq"], json!(1));
        assert_eq!(ctrl.audit_calls.load(Ordering::Relaxed), 1);

        // Cached within TTL before mutation.
        let cached = get_audit().await;
        assert_eq!(cached["seq"], json!(1));
        assert_eq!(ctrl.audit_calls.load(Ordering::Relaxed), 1);

        // Pausing a transfer invalidates guardian_audit_json immediately.
        let (st_pause, b_pause) = send_json(
            &app,
            "/api/v1/transfers/deadbeef/control",
            json!({ "action": "pause" }),
        )
        .await;
        assert_eq!(st_pause, StatusCode::OK);
        assert_eq!(b_pause["ok"], json!(true));
        assert_eq!(ctrl.control_calls.load(Ordering::Relaxed), 1);

        let refreshed = get_audit().await;
        assert_eq!(refreshed["seq"], json!(2));
        assert_eq!(ctrl.audit_calls.load(Ordering::Relaxed), 2);
    }

    #[tokio::test]
    async fn transfer_attempts_endpoint_requires_auth_and_returns_refs() {
        let ctrl = Arc::new(W02HandlerControl::default());
        let app = build_router(
            WebAppState {
                cfg: WebConfig {
                    auth_token: Some(SecretString::new("test-tok")),
                    ..Default::default()
                },
                control: ctrl,
                mcp: None,
                events: EventBus::default(),
            },
            None,
        );

        let unauth = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/v1/transfers/DEADBEEF/attempts")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        let authed = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/v1/transfers/DEADBEEF/attempts")
                    .header(header::AUTHORIZATION, "Bearer test-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(authed.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(authed.into_body(), 4096)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["attempts"][0]["job_id"], json!("job-gen2"));
        assert_eq!(body["attempts"][0]["generation"], json!(2));
        assert_eq!(body["attempts"][0]["info_hash"], json!("deadbeef"));
    }
}
