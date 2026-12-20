//! A bounded, opt-in subset of SABnzbd and NZBGet requests.
//! The native owner handles admission, checkpointing, IDs and queue mutations.
use crate::middleware::{
    check_auth, err_status, json_err, monarr_err_response, EffectiveWebConfig,
};
use crate::{WebAppState, WebReadCache};
use axum::{
    body::{to_bytes, Bytes},
    extract::{DefaultBodyLimit, Extension, FromRequest, Multipart, Request, State},
    http::{header, HeaderMap, HeaderValue, Method, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post, put},
    Json, Router,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use monarr_core::{
    config::UsenetQueueDriver, ModuleId, SecretString, UsenetDuplicateMode, UsenetDuplicatePolicy,
    UsenetFileMove, UsenetFileSelection, UsenetHistoryAction, UsenetHistoryMark,
    UsenetQueueCommand as Command, UsenetQueueFilters, UsenetSabDestination, UsenetSabSort,
};
use serde::Deserialize;
use serde_json::{json, value::RawValue, Value};
use std::{collections::BTreeMap, io::Read, sync::Arc, time::Duration};
use tokio::sync::Semaphore;

const MAX_UPLOAD: usize = 8 * 1024 * 1024;
const MAX_FIELDS: usize = 16 * 1024;
const MAX_RPC: usize = MAX_UPLOAD.div_ceil(3) * 4 + MAX_FIELDS;
const MAX_QUEUE_ROWS: usize = 10_000;
const MAX_SCHEDULE_SECS: u64 = 365 * 24 * 3600;
const MAX_SPEED_LIMIT_BPS: u64 = 10 * 1024 * 1024 * 1024;
const MAX_PREVIEW_RULES: usize = 64;
const MAX_PREVIEW_ITEMS: usize = 256;
const MAX_PREVIEW_PATTERN_BYTES: usize = 256;
const MANUAL_PAUSE_SENTINEL: &str = "9999-12-31T23:59:59Z";
const BAD: StatusCode = StatusCode::BAD_REQUEST;
const LARGE: StatusCode = StatusCode::PAYLOAD_TOO_LARGE;
const UNAUTHORIZED: StatusCode = StatusCode::UNAUTHORIZED;
type Parsed<T> = Result<T, StatusCode>;
type Fields = BTreeMap<String, String>;

enum CompatOp {
    Queue(Command),
    SabGetConfig { section: Option<String> },
    SabQueueEnriched(Command),
    SabServerStats,
    SabWarnings,
    SabStatus,
    SabGlobalPause { seconds: Option<u64> },
    SabGlobalResume { clear_manual: bool },
    SabSetSpeedLimit { bytes_per_second: Option<u64> },
    SabSetSpeedLimitPercent { percent: u8 },
    NzbStatusEnriched,
    NzbListGroupsEnriched(Command),
    NzbServerVolumes,
    NzbGlobalPause,
    NzbGlobalResume,
    NzbScheduleResume { seconds: u64 },
    NzbSetRate { kbps: u64 },
    RssPreview(RssPreviewRequest),
    SortingPreview(SortingPreviewRequest),
}

impl CompatOp {
    fn mutates(&self) -> bool {
        match self {
            Self::Queue(cmd) | Self::SabQueueEnriched(cmd) | Self::NzbListGroupsEnriched(cmd) => {
                cmd.mutates()
            }
            Self::SabGlobalPause { .. }
            | Self::SabGlobalResume { .. }
            | Self::SabSetSpeedLimit { .. }
            | Self::SabSetSpeedLimitPercent { .. }
            | Self::NzbGlobalPause
            | Self::NzbGlobalResume
            | Self::NzbScheduleResume { .. }
            | Self::NzbSetRate { .. } => true,
            Self::SabGetConfig { .. }
            | Self::SabServerStats
            | Self::SabWarnings
            | Self::SabStatus
            | Self::NzbStatusEnriched
            | Self::NzbServerVolumes
            | Self::RssPreview(_)
            | Self::SortingPreview(_) => false,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RssPreviewRuleInput {
    name: String,
    action: String,
    #[serde(default)]
    pattern: Option<String>,
    #[serde(default = "default_match_kind")]
    match_kind: String,
    #[serde(default)]
    case_sensitive: bool,
    #[serde(default)]
    min_size_bytes: Option<u64>,
    #[serde(default)]
    max_size_bytes: Option<u64>,
    #[serde(default)]
    max_age_secs: Option<u64>,
    #[serde(default)]
    categories: Vec<String>,
    #[serde(default = "default_rule_enabled")]
    enabled: bool,
}

fn default_match_kind() -> String {
    "substring".into()
}

fn default_rule_enabled() -> bool {
    true
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RssPreviewItemInput {
    id: String,
    title: String,
    #[serde(default)]
    category: String,
    #[serde(default)]
    size_bytes: Option<u64>,
    #[serde(default)]
    published_at_utc: Option<chrono::DateTime<chrono::Utc>>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RssPreviewRequest {
    rules: Vec<RssPreviewRuleInput>,
    items: Vec<RssPreviewItemInput>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SortingPreviewRequest {
    name: String,
    kind: String,
    template: String,
    approved_root: String,
    title: String,
    extension: String,
    #[serde(default)]
    year: Option<u16>,
    #[serde(default)]
    season: Option<u32>,
    #[serde(default)]
    episode: Option<u32>,
    #[serde(default)]
    episode_title: Option<String>,
    #[serde(default)]
    air_date: Option<String>,
    #[serde(default)]
    quality: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct NativePauseRequest {
    #[serde(default)]
    duration_secs: Option<u64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct NativeResumeRequest {
    #[serde(default)]
    clear_manual: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct NativeLimitsRequest {
    #[serde(deserialize_with = "Option::deserialize")]
    bytes_per_second: Option<u64>,
}

const MAX_NATIVE_BODY: usize = 256 * 1024;

#[derive(Clone)]
struct Slots(Arc<Semaphore>);

pub(super) fn router() -> Router<WebAppState> {
    let compat = Router::new()
        .route("/sabnzbd/api", post(endpoint))
        .route("/nzbget/jsonrpc", post(endpoint))
        .layer(DefaultBodyLimit::max(MAX_UPLOAD + MAX_FIELDS))
        .layer(Extension(Slots(Arc::new(Semaphore::new(2)))));

    let native = Router::new()
        .route("/api/v1/usenet/status", get(api_usenet_status))
        .route(
            "/api/v1/usenet/quotas",
            get(api_usenet_quotas_get).put(api_usenet_quotas_put),
        )
        .route(
            "/api/v1/usenet/schedule",
            get(api_usenet_schedule_get).put(api_usenet_schedule_put),
        )
        .route("/api/v1/usenet/pause", post(api_usenet_pause))
        .route("/api/v1/usenet/resume", post(api_usenet_resume))
        .route("/api/v1/usenet/limits", put(api_usenet_limits_put))
        .route("/api/v1/usenet/rss/preview", post(api_usenet_rss_preview))
        .route(
            "/api/v1/usenet/sorting/preview",
            post(api_usenet_sorting_preview),
        )
        .layer(DefaultBodyLimit::max(MAX_NATIVE_BODY));

    compat.merge(native)
}

async fn native_usenet_guard(
    st: &WebAppState,
    eff_cfg: Option<&Extension<EffectiveWebConfig>>,
    headers: &HeaderMap,
) -> Result<(), Response> {
    let web = eff_cfg.map_or(&st.cfg, |Extension(EffectiveWebConfig(c))| c.as_ref());
    if !check_auth(web, headers) {
        return Err(with_security_headers(json_err(
            UNAUTHORIZED,
            "unauthorized",
        )));
    }
    if let Err(err) = st.control.require_module_enabled(ModuleId::Usenet).await {
        return Err(with_security_headers(monarr_err_response(&err)));
    }
    Ok(())
}

async fn invalidate_transfers(cache: Option<&Extension<Arc<WebReadCache>>>) {
    if let Some(Extension(cache)) = cache {
        cache.invalidate_transfers().await;
    }
}

fn native_json_response(res: monarr_core::Result<Value>) -> Response {
    let resp = match res {
        Ok(body) => Json(body).into_response(),
        Err(monarr_core::MonarrError::Policy(msg)) if msg.contains("changed since review") => {
            json_err(StatusCode::CONFLICT, msg)
        }
        Err(err) => monarr_err_response(&err),
    };
    with_security_headers(resp)
}

async fn api_usenet_status(
    State(st): State<WebAppState>,
    eff_cfg: Option<Extension<EffectiveWebConfig>>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = native_usenet_guard(&st, eff_cfg.as_ref(), &headers).await {
        return resp;
    }
    native_json_response(st.control.usenet_native_status().await)
}

async fn api_usenet_quotas_get(
    State(st): State<WebAppState>,
    eff_cfg: Option<Extension<EffectiveWebConfig>>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = native_usenet_guard(&st, eff_cfg.as_ref(), &headers).await {
        return resp;
    }
    native_json_response(st.control.usenet_quotas_get().await)
}

async fn api_usenet_quotas_put(
    State(st): State<WebAppState>,
    eff_cfg: Option<Extension<EffectiveWebConfig>>,
    cache: Option<Extension<Arc<WebReadCache>>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(resp) = native_usenet_guard(&st, eff_cfg.as_ref(), &headers).await {
        return resp;
    }
    let payload: Value = match serde_json::from_slice::<Value>(&body) {
        Ok(v) if v.is_object() => v,
        _ => return with_security_headers(json_err(BAD, "invalid json object payload")),
    };
    let res = st.control.usenet_quotas_put(payload).await;
    if res.is_ok() {
        invalidate_transfers(cache.as_ref()).await;
    }
    native_json_response(res)
}

async fn api_usenet_schedule_get(
    State(st): State<WebAppState>,
    eff_cfg: Option<Extension<EffectiveWebConfig>>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = native_usenet_guard(&st, eff_cfg.as_ref(), &headers).await {
        return resp;
    }
    native_json_response(st.control.usenet_schedule_get().await)
}

async fn api_usenet_schedule_put(
    State(st): State<WebAppState>,
    eff_cfg: Option<Extension<EffectiveWebConfig>>,
    cache: Option<Extension<Arc<WebReadCache>>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(resp) = native_usenet_guard(&st, eff_cfg.as_ref(), &headers).await {
        return resp;
    }
    let payload: Value = match serde_json::from_slice::<Value>(&body) {
        Ok(v) if v.is_object() => v,
        _ => return with_security_headers(json_err(BAD, "invalid json object payload")),
    };
    let res = st.control.usenet_schedule_put(payload).await;
    if res.is_ok() {
        invalidate_transfers(cache.as_ref()).await;
    }
    native_json_response(res)
}

async fn api_usenet_pause(
    State(st): State<WebAppState>,
    eff_cfg: Option<Extension<EffectiveWebConfig>>,
    cache: Option<Extension<Arc<WebReadCache>>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(resp) = native_usenet_guard(&st, eff_cfg.as_ref(), &headers).await {
        return resp;
    }
    let req: NativePauseRequest = if body.is_empty() {
        NativePauseRequest::default()
    } else {
        match serde_json::from_slice(&body) {
            Ok(v) => v,
            Err(_) => return with_security_headers(json_err(BAD, "invalid pause payload")),
        }
    };
    if req
        .duration_secs
        .is_some_and(|secs| secs == 0 || secs > MAX_SCHEDULE_SECS)
    {
        return with_security_headers(json_err(BAD, "duration_secs out of bounds"));
    }
    let res = st
        .control
        .usenet_pause_set(true, req.duration_secs, false)
        .await;
    if res.is_ok() {
        invalidate_transfers(cache.as_ref()).await;
    }
    native_json_response(res)
}

async fn api_usenet_resume(
    State(st): State<WebAppState>,
    eff_cfg: Option<Extension<EffectiveWebConfig>>,
    cache: Option<Extension<Arc<WebReadCache>>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(resp) = native_usenet_guard(&st, eff_cfg.as_ref(), &headers).await {
        return resp;
    }
    let req: NativeResumeRequest = if body.is_empty() {
        NativeResumeRequest::default()
    } else {
        match serde_json::from_slice(&body) {
            Ok(v) => v,
            Err(_) => return with_security_headers(json_err(BAD, "invalid resume payload")),
        }
    };
    let clear_manual = req.clear_manual.unwrap_or(true);
    let res = st.control.usenet_pause_set(false, None, clear_manual).await;
    if res.is_ok() {
        invalidate_transfers(cache.as_ref()).await;
    }
    native_json_response(res)
}

async fn api_usenet_limits_put(
    State(st): State<WebAppState>,
    eff_cfg: Option<Extension<EffectiveWebConfig>>,
    cache: Option<Extension<Arc<WebReadCache>>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(resp) = native_usenet_guard(&st, eff_cfg.as_ref(), &headers).await {
        return resp;
    }
    let req: NativeLimitsRequest = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(_) => return with_security_headers(json_err(BAD, "invalid limits payload")),
    };
    let bps = match req.bytes_per_second {
        None | Some(0) => None,
        Some(v) if v <= MAX_SPEED_LIMIT_BPS => Some(v),
        Some(_) => {
            return with_security_headers(json_err(BAD, "bytes_per_second out of bounds"));
        }
    };
    let res = st.control.usenet_speed_limit_set(bps).await;
    if res.is_ok() {
        invalidate_transfers(cache.as_ref()).await;
    }
    native_json_response(res)
}

async fn api_usenet_rss_preview(
    State(st): State<WebAppState>,
    eff_cfg: Option<Extension<EffectiveWebConfig>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(resp) = native_usenet_guard(&st, eff_cfg.as_ref(), &headers).await {
        return resp;
    }
    let req: RssPreviewRequest = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(_) => return with_security_headers(json_err(BAD, "invalid rss preview payload")),
    };
    native_json_response(evaluate_rss_preview_report(&req, chrono::Utc::now()))
}

async fn api_usenet_sorting_preview(
    State(st): State<WebAppState>,
    eff_cfg: Option<Extension<EffectiveWebConfig>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(resp) = native_usenet_guard(&st, eff_cfg.as_ref(), &headers).await {
        return resp;
    }
    let req: SortingPreviewRequest = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(_) => return with_security_headers(json_err(BAD, "invalid sorting preview payload")),
    };
    let allowed_roots = load_allowed_sorting_roots(&st).await;
    native_json_response(evaluate_sorting_preview_report_confined(req, allowed_roots).await)
}

fn with_security_headers(mut resp: Response) -> Response {
    let headers = resp.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    resp
}

async fn endpoint(
    State(st): State<WebAppState>,
    Extension(EffectiveWebConfig(web)): Extension<EffectiveWebConfig>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    Extension(slots): Extension<Slots>,
    req: Request,
) -> Response {
    with_security_headers(endpoint_inner(st, web, cache, slots, req).await)
}

fn usenet_auth_failed_response(code: StatusCode) -> Response {
    let mut resp = json_err(code, "invalid queue request or credentials");
    if code == UNAUTHORIZED {
        resp.headers_mut()
            .insert("x-monarr-auth-failed", HeaderValue::from_static("1"));
    }
    resp
}

async fn endpoint_inner(
    st: WebAppState,
    web: Arc<monarr_core::config::WebConfig>,
    cache: Arc<WebReadCache>,
    slots: Slots,
    req: Request,
) -> Response {
    if *req.method() != Method::POST {
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    }
    let driver = match req.uri().path() {
        "/sabnzbd/api" => UsenetQueueDriver::Sabnzbd,
        "/nzbget/jsonrpc" => UsenetQueueDriver::Nzbget,
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    let cfg = &web.usenet_compat;
    let Some(key) = web.usenet_queue_key() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if req.uri().query().is_some() {
        return json_err(BAD, "use a POST body without query parameters");
    }
    // WEB-P0-06: Never let unauthenticated requests consume the 2-slot global semaphore.
    let (op, id, permit) = match driver {
        UsenetQueueDriver::Nzbget => {
            if let Err(code) = rpc_authenticate_headers(req.headers(), key) {
                return usenet_auth_failed_response(code);
            }
            let Ok(permit) = slots.0.try_acquire_owned() else {
                return StatusCode::TOO_MANY_REQUESTS.into_response();
            };
            let parse = async {
                let (mut op, id) = rpc_parse_op(req, key).await?;
                let mut held = permit;
                if let CompatOp::Queue(
                    Command::Append { bytes, .. }
                    | Command::AppendSab { bytes, .. }
                    | Command::AppendNzbget { bytes, .. },
                ) = &mut op
                {
                    if cfg.writable && bytes.starts_with(GZIP) {
                        let packed = std::mem::take(bytes);
                        let (slot, decoded) =
                            tokio::task::spawn_blocking(move || (held, gunzip(&packed)))
                                .await
                                .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
                        held = slot;
                        *bytes = decoded?;
                    }
                }
                Ok::<_, StatusCode>((op, Some(id), held))
            };
            match tokio::time::timeout(Duration::from_secs(30), parse).await {
                Ok(Ok(v)) => v,
                Ok(Err(code)) => return usenet_auth_failed_response(code),
                Err(_) => return StatusCode::REQUEST_TIMEOUT.into_response(),
            }
        }
        UsenetQueueDriver::Sabnzbd => {
            // Authenticate & parse form body under a short timeout BEFORE acquiring a slot.
            let mut op =
                match tokio::time::timeout(Duration::from_secs(3), sab_parse_op(req, key)).await {
                    Ok(Ok(op)) => op,
                    Ok(Err(code)) => return usenet_auth_failed_response(code),
                    Err(_) => return StatusCode::REQUEST_TIMEOUT.into_response(),
                };
            let Ok(mut permit) = slots.0.try_acquire_owned() else {
                return StatusCode::TOO_MANY_REQUESTS.into_response();
            };
            if let CompatOp::Queue(
                Command::Append { bytes, .. }
                | Command::AppendSab { bytes, .. }
                | Command::AppendNzbget { bytes, .. },
            ) = &mut op
            {
                if cfg.writable && bytes.starts_with(GZIP) {
                    let packed = std::mem::take(bytes);
                    let decoded = tokio::time::timeout(
                        Duration::from_secs(30),
                        tokio::task::spawn_blocking(move || (permit, gunzip(&packed))),
                    )
                    .await;
                    match decoded {
                        Ok(Ok((slot, Ok(plain)))) => {
                            permit = slot;
                            *bytes = plain;
                        }
                        Ok(Ok((_, Err(code)))) => return usenet_auth_failed_response(code),
                        Ok(Err(_)) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
                        Err(_) => return StatusCode::REQUEST_TIMEOUT.into_response(),
                    }
                }
            }
            (op, None, permit)
        }
    };
    let write = op.mutates();
    if write && !cfg.writable {
        // An authenticated refusal is a definitive negative acknowledgement.
        // HTTP 403 instead suspends polling in existing queue clients.
        let mut reply = match driver {
            UsenetQueueDriver::Sabnzbd
                if matches!(op, CompatOp::Queue(Command::MoveFiles { .. })) =>
            {
                json!({"status":false,"nzf_ids":[]})
            }
            UsenetQueueDriver::Sabnzbd
                if matches!(
                    op,
                    CompatOp::SabGlobalPause { .. }
                        | CompatOp::SabGlobalResume { .. }
                        | CompatOp::SabSetSpeedLimit { .. }
                        | CompatOp::SabSetSpeedLimitPercent { .. }
                ) =>
            {
                json!({"status":false})
            }
            UsenetQueueDriver::Sabnzbd => json!({"status":false,"nzo_ids":[]}),
            UsenetQueueDriver::Nzbget => match op {
                CompatOp::Queue(Command::Append { .. } | Command::AppendNzbget { .. }) => {
                    json!({"result":0})
                }
                _ => json!({"result":false}),
            },
        };
        if let Some(id) = id {
            id.attach(&mut reply);
        }
        return Json(reply).into_response();
    }
    if let Err(err) = st.control.require_module_enabled(ModuleId::Usenet).await {
        return json_err(err_status(&err), "native queue unavailable");
    }
    // Keep decoder errors, form data, subjects, provider details and paths
    // out of the wire format, even when the underlying operation failed.
    let result = if write {
        // A disconnected HTTP caller must not cancel a reservation between
        // the SQLite commit and the in-memory insert. Bound detached work too.
        let task = tokio::spawn(async move {
            let _held = permit;
            let result = execute_compat_op(&st, driver, op, &web.usenet_compat).await;
            cache.invalidate_transfers().await;
            result
        });
        match task.await {
            Ok(result) => result,
            Err(_) => return json_err(StatusCode::INTERNAL_SERVER_ERROR, "queue outcome unknown"),
        }
    } else {
        execute_compat_op(&st, driver, op, &web.usenet_compat).await
    };
    match result {
        Ok(mut body) => {
            if let Some(id) = id {
                id.attach(&mut body);
            }
            Json(body).into_response()
        }
        Err(err) => {
            let code = err_status(&err);
            // A 403 would tell the external adapter to block a valid key.
            let status = if code == StatusCode::FORBIDDEN {
                StatusCode::CONFLICT
            } else {
                code
            };
            json_err(status, "queue operation refused")
        }
    }
}

async fn load_compat_telemetry(
    st: &WebAppState,
    now: chrono::DateTime<chrono::Utc>,
) -> monarr_core::Result<CompatTelemetry> {
    match st.control.usenet_native_status().await {
        Ok(native) => Ok(derive_compat_telemetry_from_native(&native, now)),
        Err(monarr_core::MonarrError::ModuleNotCompiled(_)) => {
            let status = st.control.status_json().await?;
            let cfg = st.control.get_redacted_config().await?;
            Ok(derive_compat_telemetry(&status, &cfg, now))
        }
        Err(err) => Err(err),
    }
}

fn derive_compat_telemetry_from_native(
    native: &Value,
    now: chrono::DateTime<chrono::Utc>,
) -> CompatTelemetry {
    use chrono::{DateTime, Utc};

    let parse_dt = |v: Option<&Value>| {
        v.and_then(Value::as_str)
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|dt| dt.with_timezone(&Utc))
    };

    let raw_state = native.get("pause_state").and_then(Value::as_str);
    let raw_source = native.get("pause_source").and_then(Value::as_str);
    let manual_paused = native
        .get("manual_paused")
        .and_then(Value::as_bool)
        .unwrap_or(
            matches!(
                raw_state,
                Some("manual_paused" | "manual_and_scheduled_paused")
            ) || matches!(raw_source, Some("manual" | "both")),
        );
    let scheduled_paused = native
        .get("scheduled_paused")
        .and_then(Value::as_bool)
        .unwrap_or(
            matches!(
                raw_state,
                Some("scheduled_paused" | "manual_and_scheduled_paused")
            ) || matches!(raw_source, Some("schedule" | "both")),
        );

    let (pause_state, pause_source) = match (manual_paused, scheduled_paused) {
        (false, false) => ("active", "none"),
        (false, true) => ("scheduled_paused", "schedule"),
        (true, false) => ("manual_paused", "manual"),
        (true, true) => ("manual_and_scheduled_paused", "both"),
    };

    let next_transition_at_utc = parse_dt(native.get("next_transition_at_utc"));
    let next_transition_countdown_secs = native
        .get("next_transition_countdown_secs")
        .and_then(Value::as_u64)
        .or_else(|| {
            next_transition_at_utc
                .map(|at| (at - now).num_seconds().max(0).try_into().unwrap_or(0u64))
        });

    let speed_limit_bps = native
        .get("speed_limit_bytes_per_second")
        .and_then(Value::as_u64)
        .or_else(|| native.get("bandwidth_limit").and_then(Value::as_u64));

    let (_, default_next_reset) = utc_window_bounds("daily", now);
    let quota_obj = native.get("quota").or_else(|| native.get("daily_quota"));
    let quota_limit_bytes = quota_obj
        .and_then(|q| q.get("limit_bytes"))
        .and_then(Value::as_u64);
    let quota_used_bytes = quota_obj
        .and_then(|q| q.get("used_bytes").or_else(|| q.get("charged_bytes")))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let quota_remaining_bytes = quota_obj
        .and_then(|q| q.get("remaining_bytes"))
        .and_then(Value::as_u64)
        .or_else(|| quota_limit_bytes.map(|lim| lim.saturating_sub(quota_used_bytes)));
    let quota_exhausted = quota_obj
        .and_then(|q| q.get("exhausted").or_else(|| q.get("blocked")))
        .and_then(Value::as_bool)
        .unwrap_or_else(|| quota_remaining_bytes.is_some_and(|rem| rem == 0));
    let quota_reset_at_utc =
        parse_dt(quota_obj.and_then(|q| q.get("next_reset_at_utc"))).unwrap_or(default_next_reset);
    let quota_reset_countdown_secs = quota_obj
        .and_then(|q| q.get("reset_countdown_secs"))
        .and_then(Value::as_u64)
        .unwrap_or_else(|| {
            (quota_reset_at_utc - now)
                .num_seconds()
                .max(0)
                .try_into()
                .unwrap_or(0u64)
        });

    let mut providers = Vec::new();
    if let Some(arr) = native.get("providers").and_then(Value::as_array) {
        for p in arr {
            let Some(name) = p
                .get("name")
                .or_else(|| p.get("provider_name"))
                .and_then(Value::as_str)
            else {
                continue;
            };
            let priority = p.get("priority").and_then(Value::as_u64).unwrap_or(0);
            let window = p
                .get("window")
                .and_then(Value::as_str)
                .unwrap_or("daily")
                .to_owned();
            let (default_start, default_next) = utc_window_bounds(&window, now);
            let window_start_utc = parse_dt(p.get("window_start_utc")).unwrap_or(default_start);
            let next_reset_at_utc = parse_dt(p.get("next_reset_at_utc")).unwrap_or(default_next);
            let used_bytes = p.get("used_bytes").and_then(Value::as_u64).unwrap_or(0);
            let limit_bytes = p.get("limit_bytes").and_then(Value::as_u64);
            let remaining_bytes = p
                .get("remaining_bytes")
                .and_then(Value::as_u64)
                .or_else(|| limit_bytes.map(|lim| lim.saturating_sub(used_bytes)));
            let exhausted = p
                .get("exhausted")
                .and_then(Value::as_bool)
                .unwrap_or_else(|| remaining_bytes.is_some_and(|rem| rem == 0));
            let reset_countdown_secs = p
                .get("reset_countdown_secs")
                .and_then(Value::as_u64)
                .unwrap_or_else(|| {
                    (next_reset_at_utc - now)
                        .num_seconds()
                        .max(0)
                        .try_into()
                        .unwrap_or(0u64)
                });
            let auth_rejected = p
                .get("auth_rejected")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let last_failure_class = p
                .get("last_failure_class")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let failover_eligible = p
                .get("failover_eligible")
                .and_then(Value::as_bool)
                .unwrap_or(!auth_rejected && !exhausted);
            providers.push(ProviderTelemetry {
                name: name.to_owned(),
                priority,
                window,
                limit_bytes,
                used_bytes,
                remaining_bytes,
                exhausted,
                window_start_utc,
                next_reset_at_utc,
                reset_countdown_secs,
                auth_rejected,
                last_failure_class,
                failover_eligible,
            });
        }
    }
    providers.sort_by_key(|p| (p.priority, p.name.clone()));

    let failover_active = native
        .get("failover_active")
        .and_then(Value::as_bool)
        .unwrap_or_else(|| {
            providers
                .iter()
                .filter(|p| p.exhausted || p.auth_rejected || p.last_failure_class.is_some())
                .map(|p| p.priority)
                .min()
                .is_some_and(|blocked_prio| {
                    providers
                        .iter()
                        .any(|p| p.failover_eligible && p.priority >= blocked_prio)
                })
        });

    CompatTelemetry {
        evaluated_at_utc: now,
        manual_paused,
        scheduled_paused,
        pause_state,
        pause_source,
        next_transition_at_utc,
        next_transition_countdown_secs,
        speed_limit_bps,
        quota_limit_bytes,
        quota_used_bytes,
        quota_remaining_bytes,
        quota_exhausted,
        quota_reset_at_utc,
        quota_reset_countdown_secs,
        failover_active,
        providers,
    }
}

async fn execute_compat_op(
    st: &WebAppState,
    driver: UsenetQueueDriver,
    op: CompatOp,
    scope: &monarr_core::config::UsenetCompatConfig,
) -> monarr_core::Result<Value> {
    let now = chrono::Utc::now();
    match op {
        CompatOp::Queue(cmd) => st.control.usenet_queue(driver, cmd, scope).await,
        CompatOp::SabGetConfig { section } => match section.as_deref() {
            None => {
                let body = st
                    .control
                    .usenet_queue(driver, Command::Categories, scope)
                    .await?;
                Ok(render_sab_get_config(&body))
            }
            Some("categories") => {
                let body = st
                    .control
                    .usenet_queue(driver, Command::Categories, scope)
                    .await?;
                Ok(json!({
                    "config": {
                        "categories": render_sab_get_config(&body)["config"]["categories"]
                    }
                }))
            }
            Some("misc") => {
                let telemetry = load_compat_telemetry(st, now).await?;
                Ok(render_sab_get_config_misc(&telemetry))
            }
            Some("servers") => {
                let telemetry = load_compat_telemetry(st, now).await?;
                Ok(render_sab_get_config_servers(&telemetry))
            }
            Some(_) => Err(monarr_core::MonarrError::Parse(
                "invalid get_config section".into(),
            )),
        },
        CompatOp::SabQueueEnriched(cmd) => {
            let mut body = st.control.usenet_queue(driver, cmd, scope).await?;
            if let Ok(telemetry) = load_compat_telemetry(st, now).await {
                enrich_sab_queue(&mut body, &telemetry);
            }
            Ok(body)
        }
        CompatOp::SabServerStats => {
            let telemetry = load_compat_telemetry(st, now).await?;
            Ok(render_sab_server_stats(&telemetry))
        }
        CompatOp::SabWarnings => {
            let telemetry = load_compat_telemetry(st, now).await?;
            Ok(render_sab_warnings(&telemetry))
        }
        CompatOp::SabStatus => {
            let telemetry = load_compat_telemetry(st, now).await?;
            Ok(render_sab_status(&telemetry))
        }
        CompatOp::SabGlobalPause { seconds } => {
            let duration = seconds.map(|s| s.min(MAX_SCHEDULE_SECS));
            match st.control.usenet_pause_set(true, duration, false).await {
                Ok(val) => {
                    let is_manual = duration.is_none();
                    let preserved = val
                        .get("manual_pause_preserved")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let pause_state =
                        val.get("pause_state")
                            .and_then(Value::as_str)
                            .unwrap_or(if preserved {
                                "manual_and_scheduled_paused"
                            } else if is_manual {
                                "manual_paused"
                            } else {
                                "scheduled_paused"
                            });
                    let pause_source =
                        val.get("pause_source")
                            .and_then(Value::as_str)
                            .unwrap_or(if preserved {
                                "both"
                            } else if is_manual {
                                "manual"
                            } else {
                                "schedule"
                            });
                    return Ok(json!({
                        "status": true,
                        "paused": val.get("paused").and_then(Value::as_bool).unwrap_or(true),
                        "pause_state": pause_state,
                        "pause_source": pause_source,
                        "manual_pause_preserved": preserved,
                        "next_transition_at_utc": val.get("next_transition_at_utc").cloned().unwrap_or(Value::Null),
                        "next_transition_countdown_secs": val.get("next_transition_countdown_secs").cloned().unwrap_or_else(|| json!(duration)),
                    }));
                }
                Err(monarr_core::MonarrError::ModuleNotCompiled(_)) => {}
                Err(err) => return Err(err),
            }
            let status = st.control.status_json().await?;
            let cfg = st.control.get_redacted_config().await?;
            let current = derive_compat_telemetry(&status, &cfg, now);
            let target_until = match seconds {
                None => MANUAL_PAUSE_SENTINEL.to_owned(),
                Some(_) if current.manual_paused => {
                    // Never shorten an active manual operator pause into a timed scheduled pause.
                    return Ok(json!({
                        "status": true,
                        "paused": true,
                        "pause_state": "manual_and_scheduled_paused",
                        "pause_source": "both",
                        "manual_pause_preserved": true
                    }));
                }
                Some(s) => {
                    let bounded = s.min(MAX_SCHEDULE_SECS);
                    (now + chrono::TimeDelta::seconds(bounded as i64)).to_rfc3339()
                }
            };
            st.control
                .patch_config(json!({ "usenet": { "pause_until": target_until } }))
                .await?;
            let is_manual = seconds.is_none();
            let countdown = seconds.map(|s| s.min(MAX_SCHEDULE_SECS));
            Ok(json!({
                "status": true,
                "paused": true,
                "pause_state": if is_manual { "manual_paused" } else { "scheduled_paused" },
                "pause_source": if is_manual { "manual" } else { "schedule" },
                "next_transition_at_utc": if is_manual { Value::Null } else { json!(target_until) },
                "next_transition_countdown_secs": countdown,
            }))
        }
        CompatOp::SabGlobalResume { clear_manual } => {
            match st.control.usenet_pause_set(false, None, clear_manual).await {
                Ok(val) => {
                    let preserved = val
                        .get("manual_pause_preserved")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let paused = val
                        .get("paused")
                        .and_then(Value::as_bool)
                        .unwrap_or(preserved);
                    return Ok(json!({
                        "status": true,
                        "paused": paused,
                        "pause_state": val.get("pause_state").and_then(Value::as_str).unwrap_or(if preserved { "manual_paused" } else { "active" }),
                        "pause_source": val.get("pause_source").and_then(Value::as_str).unwrap_or(if preserved { "manual" } else { "none" }),
                        "manual_pause_preserved": preserved,
                    }));
                }
                Err(monarr_core::MonarrError::ModuleNotCompiled(_)) => {}
                Err(err) => return Err(err),
            }
            let status = st.control.status_json().await?;
            let cfg = st.control.get_redacted_config().await?;
            let current = derive_compat_telemetry(&status, &cfg, now);
            if !clear_manual && current.manual_paused {
                // Scheduled resume MUST NEVER clear an explicit manual operator pause.
                return Ok(json!({
                    "status": true,
                    "paused": true,
                    "pause_state": "manual_paused",
                    "pause_source": "manual",
                    "manual_pause_preserved": true,
                }));
            }
            st.control
                .patch_config(json!({ "usenet": { "pause_until": Value::Null } }))
                .await?;
            Ok(json!({
                "status": true,
                "paused": false,
                "pause_state": "active",
                "pause_source": "none",
                "manual_pause_preserved": false,
            }))
        }
        CompatOp::SabSetSpeedLimit { bytes_per_second } => {
            match st.control.usenet_speed_limit_set(bytes_per_second).await {
                Ok(_) => {
                    return Ok(json!({
                        "status": true,
                        "speed_limit_bytes_per_second": bytes_per_second,
                    }));
                }
                Err(monarr_core::MonarrError::ModuleNotCompiled(_)) => {}
                Err(err) => return Err(err),
            }
            st.control
                .patch_config(json!({
                    "usenet": { "speed_limit_bytes_per_second": bytes_per_second }
                }))
                .await?;
            Ok(json!({
                "status": true,
                "speed_limit_bytes_per_second": bytes_per_second,
            }))
        }
        CompatOp::SabSetSpeedLimitPercent { percent } => {
            let bytes_per_second = if percent == 0 {
                None
            } else {
                let cfg_val = st.control.get_redacted_config().await?;
                let baseline = cfg_val
                    .pointer("/usenet/max_speed_bytes_per_second")
                    .or_else(|| cfg_val.pointer("/usenet/speed_limit_bytes_per_second"))
                    .and_then(Value::as_u64)
                    .filter(|&v| v > 0)
                    .ok_or_else(|| {
                        monarr_core::MonarrError::Parse(
                            "percentage speedlimit requires a configured baseline speed limit"
                                .into(),
                        )
                    })?;
                let scaled = baseline
                    .saturating_mul(u64::from(percent))
                    .saturating_div(100)
                    .clamp(1, MAX_SPEED_LIMIT_BPS);
                Some(scaled)
            };
            match st.control.usenet_speed_limit_set(bytes_per_second).await {
                Ok(_) => {
                    return Ok(json!({
                        "status": true,
                        "speed_limit_bytes_per_second": bytes_per_second,
                    }));
                }
                Err(monarr_core::MonarrError::ModuleNotCompiled(_)) => {}
                Err(err) => return Err(err),
            }
            st.control
                .patch_config(json!({
                    "usenet": { "speed_limit_bytes_per_second": bytes_per_second }
                }))
                .await?;
            Ok(json!({
                "status": true,
                "speed_limit_bytes_per_second": bytes_per_second,
            }))
        }
        CompatOp::NzbStatusEnriched => {
            let mut body = st
                .control
                .usenet_queue(driver, Command::Status, scope)
                .await?;
            if let Ok(telemetry) = load_compat_telemetry(st, now).await {
                enrich_nzb_status(&mut body, &telemetry);
            }
            Ok(body)
        }
        CompatOp::NzbListGroupsEnriched(cmd) => {
            let mut body = st.control.usenet_queue(driver, cmd, scope).await?;
            let has_rows = body
                .get("result")
                .and_then(Value::as_array)
                .is_some_and(|arr| !arr.is_empty());
            let telemetry = if has_rows {
                load_compat_telemetry(st, now).await.ok()
            } else {
                None
            };
            if let Some(telemetry) = telemetry {
                enrich_nzb_listgroups(&mut body, &telemetry);
            }
            Ok(body)
        }
        CompatOp::NzbServerVolumes => {
            let telemetry = load_compat_telemetry(st, now).await?;
            Ok(render_nzb_server_volumes(&telemetry))
        }
        CompatOp::NzbGlobalPause => {
            match st.control.usenet_pause_set(true, None, false).await {
                Ok(_) => return Ok(json!({ "result": true })),
                Err(monarr_core::MonarrError::ModuleNotCompiled(_)) => {}
                Err(err) => return Err(err),
            }
            st.control
                .patch_config(json!({ "usenet": { "pause_until": MANUAL_PAUSE_SENTINEL } }))
                .await?;
            Ok(json!({ "result": true }))
        }
        CompatOp::NzbGlobalResume => {
            match st.control.usenet_pause_set(false, None, true).await {
                Ok(_) => return Ok(json!({ "result": true })),
                Err(monarr_core::MonarrError::ModuleNotCompiled(_)) => {}
                Err(err) => return Err(err),
            }
            st.control
                .patch_config(json!({ "usenet": { "pause_until": Value::Null } }))
                .await?;
            Ok(json!({ "result": true }))
        }
        CompatOp::NzbScheduleResume { seconds } => {
            let duration = (seconds > 0).then(|| seconds.min(MAX_SCHEDULE_SECS));
            match st
                .control
                .usenet_pause_set(seconds > 0, duration, false)
                .await
            {
                Ok(val) => {
                    if val
                        .get("manual_pause_preserved")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
                    {
                        return Ok(json!({
                            "result": false,
                            "pause_state": val.get("pause_state").and_then(Value::as_str).unwrap_or(if seconds > 0 { "manual_and_scheduled_paused" } else { "manual_paused" }),
                            "pause_source": val.get("pause_source").and_then(Value::as_str).unwrap_or(if seconds > 0 { "both" } else { "manual" }),
                            "manual_pause_preserved": true,
                        }));
                    }
                    return Ok(json!({ "result": true }));
                }
                Err(monarr_core::MonarrError::ModuleNotCompiled(_)) => {}
                Err(err) => return Err(err),
            }
            let status = st.control.status_json().await?;
            let cfg = st.control.get_redacted_config().await?;
            let current = derive_compat_telemetry(&status, &cfg, now);
            if current.manual_paused {
                // Scheduled resume or timed pause MUST NEVER clear or shorten an explicit manual pause.
                return Ok(json!({
                    "result": false,
                    "pause_state": if seconds > 0 { "manual_and_scheduled_paused" } else { "manual_paused" },
                    "pause_source": if seconds > 0 { "both" } else { "manual" },
                    "manual_pause_preserved": true,
                }));
            }
            let next_until = if seconds == 0 {
                Value::Null
            } else {
                let bounded = seconds.min(MAX_SCHEDULE_SECS);
                json!((now + chrono::TimeDelta::seconds(bounded as i64)).to_rfc3339())
            };
            st.control
                .patch_config(json!({ "usenet": { "pause_until": next_until } }))
                .await?;
            Ok(json!({ "result": true }))
        }
        CompatOp::NzbSetRate { kbps } => {
            let bps = if kbps == 0 {
                None
            } else {
                Some(kbps.saturating_mul(1024).min(MAX_SPEED_LIMIT_BPS))
            };
            match st.control.usenet_speed_limit_set(bps).await {
                Ok(_) => return Ok(json!({ "result": true })),
                Err(monarr_core::MonarrError::ModuleNotCompiled(_)) => {}
                Err(err) => return Err(err),
            }
            st.control
                .patch_config(json!({ "usenet": { "speed_limit_bytes_per_second": bps } }))
                .await?;
            Ok(json!({ "result": true }))
        }
        CompatOp::RssPreview(req) => evaluate_rss_preview(&req, now, driver),
        CompatOp::SortingPreview(req) => {
            let allowed_roots = load_allowed_sorting_roots(st).await;
            let preview = evaluate_sorting_preview_report_confined(req, allowed_roots).await?;
            Ok(match driver {
                UsenetQueueDriver::Sabnzbd => json!({ "sorting_preview": preview }),
                UsenetQueueDriver::Nzbget => json!({ "result": preview }),
            })
        }
    }
}

struct ProviderTelemetry {
    name: String,
    priority: u64,
    window: String,
    limit_bytes: Option<u64>,
    used_bytes: u64,
    remaining_bytes: Option<u64>,
    exhausted: bool,
    window_start_utc: chrono::DateTime<chrono::Utc>,
    next_reset_at_utc: chrono::DateTime<chrono::Utc>,
    reset_countdown_secs: u64,
    auth_rejected: bool,
    last_failure_class: Option<String>,
    failover_eligible: bool,
}

struct CompatTelemetry {
    evaluated_at_utc: chrono::DateTime<chrono::Utc>,
    manual_paused: bool,
    scheduled_paused: bool,
    pause_state: &'static str,
    pause_source: &'static str,
    next_transition_at_utc: Option<chrono::DateTime<chrono::Utc>>,
    next_transition_countdown_secs: Option<u64>,
    speed_limit_bps: Option<u64>,
    quota_limit_bytes: Option<u64>,
    quota_used_bytes: u64,
    quota_remaining_bytes: Option<u64>,
    quota_exhausted: bool,
    quota_reset_at_utc: chrono::DateTime<chrono::Utc>,
    quota_reset_countdown_secs: u64,
    failover_active: bool,
    providers: Vec<ProviderTelemetry>,
}

fn utc_window_bounds(
    window: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> (chrono::DateTime<chrono::Utc>, chrono::DateTime<chrono::Utc>) {
    use chrono::{Datelike, NaiveDate, TimeDelta, TimeZone, Utc};
    let date = now.date_naive();
    let (start_date, next_date) = match window {
        "weekly" => {
            let offset = i64::from(date.weekday().num_days_from_monday());
            let monday = date - TimeDelta::days(offset);
            (monday, monday + TimeDelta::days(7))
        }
        "monthly" => {
            let start = NaiveDate::from_ymd_opt(date.year(), date.month(), 1)
                .expect("valid first of month");
            let (ny, nm) = if date.month() == 12 {
                (date.year() + 1, 1)
            } else {
                (date.year(), date.month() + 1)
            };
            let next = NaiveDate::from_ymd_opt(ny, nm, 1).expect("valid first of next month");
            (start, next)
        }
        _ => (date, date + TimeDelta::days(1)),
    };
    (
        Utc.from_utc_datetime(&start_date.and_hms_opt(0, 0, 0).expect("midnight")),
        Utc.from_utc_datetime(&next_date.and_hms_opt(0, 0, 0).expect("midnight")),
    )
}

fn derive_compat_telemetry(
    status: &Value,
    cfg: &Value,
    now: chrono::DateTime<chrono::Utc>,
) -> CompatTelemetry {
    use chrono::{DateTime, Datelike, Utc};

    let native = status
        .get("usenet")
        .and_then(|u| u.get("native"))
        .unwrap_or(&Value::Null);
    let usenet_cfg = cfg.get("usenet").unwrap_or(&Value::Null);

    let pause_until = usenet_cfg
        .get("pause_until")
        .and_then(Value::as_str)
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.with_timezone(&Utc));

    let sched = native.get("schedule");
    let manual_from_sentinel = pause_until.is_some_and(|dt| dt.year() >= 9000);
    let scheduled_from_until = pause_until.is_some_and(|dt| dt > now && dt.year() < 9000);
    let manual_paused = sched
        .and_then(|s| s.get("manual_paused"))
        .and_then(Value::as_bool)
        .unwrap_or(manual_from_sentinel);
    let scheduled_paused = sched
        .and_then(|s| s.get("scheduled_paused"))
        .and_then(Value::as_bool)
        .unwrap_or(scheduled_from_until);

    let (pause_state, pause_source) = match (manual_paused, scheduled_paused) {
        (false, false) => ("active", "none"),
        (false, true) => ("scheduled_paused", "schedule"),
        (true, false) => ("manual_paused", "manual"),
        (true, true) => ("manual_and_scheduled_paused", "both"),
    };

    let next_transition_at_utc = sched
        .and_then(|s| s.get("next_transition_at_utc"))
        .and_then(Value::as_str)
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.with_timezone(&Utc))
        .or_else(|| pause_until.filter(|dt| *dt > now && dt.year() < 9000));
    let next_transition_countdown_secs =
        next_transition_at_utc.map(|at| (at - now).num_seconds().max(0).try_into().unwrap_or(0u64));

    let speed_limit_bps = sched
        .and_then(|s| s.get("effective_speed_limit_bps"))
        .and_then(Value::as_u64)
        .or_else(|| native.get("bandwidth_limit").and_then(Value::as_u64))
        .or_else(|| {
            usenet_cfg
                .get("speed_limit_bytes_per_second")
                .and_then(Value::as_u64)
        });

    let (_, default_next_reset) = utc_window_bounds("daily", now);
    let daily_quota = native.get("daily_quota");
    let quota_limit_bytes = daily_quota
        .and_then(|q| q.get("limit_bytes"))
        .and_then(Value::as_u64)
        .or_else(|| usenet_cfg.get("daily_quota_bytes").and_then(Value::as_u64));
    let quota_used_bytes = daily_quota
        .and_then(|q| q.get("charged_bytes"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let quota_remaining_bytes = quota_limit_bytes.map(|lim| lim.saturating_sub(quota_used_bytes));
    let quota_exhausted = daily_quota
        .and_then(|q| q.get("blocked"))
        .and_then(Value::as_bool)
        .unwrap_or_else(|| quota_remaining_bytes.is_some_and(|rem| rem == 0));
    let quota_reset_at_utc = default_next_reset;
    let quota_reset_countdown_secs = (quota_reset_at_utc - now)
        .num_seconds()
        .max(0)
        .try_into()
        .unwrap_or(0u64);

    let cfg_priorities: BTreeMap<String, u64> = usenet_cfg
        .get("servers")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|s| {
                    let name = s.get("name").and_then(Value::as_str)?.to_owned();
                    let prio = s.get("priority").and_then(Value::as_u64).unwrap_or(0);
                    Some((name, prio))
                })
                .collect()
        })
        .unwrap_or_default();

    let per_provider_quotas: BTreeMap<String, &Value> = native
        .get("provider_quotas")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|q| {
                    let name = q.get("provider_name").and_then(Value::as_str)?.to_owned();
                    Some((name, q))
                })
                .collect()
        })
        .unwrap_or_default();

    let mut providers = Vec::new();
    if let Some(servers) = native.get("servers").and_then(Value::as_array) {
        for srv in servers {
            let Some(name) = srv.get("name").and_then(Value::as_str) else {
                continue;
            };
            let priority = cfg_priorities.get(name).copied().unwrap_or(0);
            let auth_rejected = srv
                .get("auth_rejected")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let last_failure_class = srv
                .get("last_failure_class")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let pq = per_provider_quotas.get(name).copied();
            let window = pq
                .and_then(|q| q.get("window"))
                .and_then(Value::as_str)
                .unwrap_or("daily")
                .to_owned();
            let (default_start, default_next) = utc_window_bounds(&window, now);
            let window_start_utc = pq
                .and_then(|q| q.get("window_start_utc"))
                .and_then(Value::as_str)
                .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                .map(|dt| dt.with_timezone(&Utc))
                .unwrap_or(default_start);
            let next_reset_at_utc = pq
                .and_then(|q| q.get("next_reset_at_utc"))
                .and_then(Value::as_str)
                .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                .map(|dt| dt.with_timezone(&Utc))
                .unwrap_or(default_next);
            let used_bytes = pq
                .and_then(|q| q.get("used_bytes"))
                .and_then(Value::as_u64)
                .or_else(|| srv.get("body_wire_bytes").and_then(Value::as_u64))
                .unwrap_or(0);
            let limit_bytes = pq
                .and_then(|q| q.get("limit_bytes"))
                .and_then(Value::as_u64)
                .or(quota_limit_bytes);
            let remaining_bytes = pq
                .and_then(|q| q.get("remaining_bytes"))
                .and_then(Value::as_u64)
                .or_else(|| limit_bytes.map(|lim| lim.saturating_sub(used_bytes)));
            let exhausted = pq
                .and_then(|q| q.get("exhausted"))
                .and_then(Value::as_bool)
                .unwrap_or_else(|| quota_exhausted || remaining_bytes.is_some_and(|rem| rem == 0));
            let reset_countdown_secs = (next_reset_at_utc - now)
                .num_seconds()
                .max(0)
                .try_into()
                .unwrap_or(0u64);
            let failover_eligible = !auth_rejected && !exhausted;
            providers.push(ProviderTelemetry {
                name: name.to_owned(),
                priority,
                window,
                limit_bytes,
                used_bytes,
                remaining_bytes,
                exhausted,
                window_start_utc,
                next_reset_at_utc,
                reset_countdown_secs,
                auth_rejected,
                last_failure_class,
                failover_eligible,
            });
        }
    }
    providers.sort_by_key(|p| (p.priority, p.name.clone()));

    let min_unavailable_prio = providers
        .iter()
        .filter(|p| p.exhausted || p.auth_rejected || p.last_failure_class.is_some())
        .map(|p| p.priority)
        .min();
    let failover_active = min_unavailable_prio.is_some_and(|blocked_prio| {
        providers
            .iter()
            .any(|p| p.failover_eligible && p.priority >= blocked_prio)
    });

    CompatTelemetry {
        evaluated_at_utc: now,
        manual_paused,
        scheduled_paused,
        pause_state,
        pause_source,
        next_transition_at_utc,
        next_transition_countdown_secs,
        speed_limit_bps,
        quota_limit_bytes,
        quota_used_bytes,
        quota_remaining_bytes,
        quota_exhausted,
        quota_reset_at_utc,
        quota_reset_countdown_secs,
        failover_active,
        providers,
    }
}

fn enrich_sab_queue(body: &mut Value, t: &CompatTelemetry) {
    let Some(queue) = body.get_mut("queue").and_then(Value::as_object_mut) else {
        return;
    };
    queue.insert(
        "paused".into(),
        json!(t.manual_paused || t.scheduled_paused),
    );
    queue.insert("pause_state".into(), json!(t.pause_state));
    queue.insert("pause_source".into(), json!(t.pause_source));
    queue.insert("manual_paused".into(), json!(t.manual_paused));
    queue.insert("scheduled_paused".into(), json!(t.scheduled_paused));
    queue.insert(
        "pause_int".into(),
        json!(t
            .next_transition_countdown_secs
            .map_or_else(|| "0".to_owned(), |s| s.to_string())),
    );
    queue.insert(
        "next_transition_at_utc".into(),
        json!(t.next_transition_at_utc.map(|dt| dt.to_rfc3339())),
    );
    queue.insert(
        "next_transition_countdown_secs".into(),
        json!(t.next_transition_countdown_secs),
    );
    queue.insert(
        "speedlimit_abs".into(),
        json!(t.speed_limit_bps.unwrap_or(0)),
    );
    queue.insert("have_quota".into(), json!(t.quota_limit_bytes.is_some()));
    queue.insert("quota".into(), json!(t.quota_limit_bytes.unwrap_or(0)));
    queue.insert(
        "left_quota".into(),
        json!(t.quota_remaining_bytes.unwrap_or(0)),
    );
    queue.insert("quota_exhausted".into(), json!(t.quota_exhausted));
    queue.insert(
        "quota_reset_at_utc".into(),
        json!(t.quota_reset_at_utc.to_rfc3339()),
    );
    queue.insert(
        "quota_reset_countdown_secs".into(),
        json!(t.quota_reset_countdown_secs),
    );
    queue.insert("failover_active".into(), json!(t.failover_active));
}

fn render_sab_server_stats(t: &CompatTelemetry) -> Value {
    let mut servers = serde_json::Map::new();
    let mut total = 0u64;
    for p in &t.providers {
        total = total.saturating_add(p.used_bytes);
        servers.insert(
            p.name.clone(),
            json!({
                "priority": p.priority,
                "window": p.window,
                "total": p.used_bytes,
                "limit_bytes": p.limit_bytes,
                "remaining_bytes": p.remaining_bytes,
                "exhausted": p.exhausted,
                "window_start_utc": p.window_start_utc.to_rfc3339(),
                "next_reset_at_utc": p.next_reset_at_utc.to_rfc3339(),
                "reset_countdown_secs": p.reset_countdown_secs,
                "failover_eligible": p.failover_eligible,
                "auth_rejected": p.auth_rejected,
                "last_failure_class": p.last_failure_class,
            }),
        );
    }
    json!({
        "evaluated_at_utc": t.evaluated_at_utc.to_rfc3339(),
        "total": total,
        "failover_active": t.failover_active,
        "servers": Value::Object(servers),
    })
}

fn render_sab_warnings(t: &CompatTelemetry) -> Value {
    let mut warnings = Vec::new();
    let ts = t.evaluated_at_utc.timestamp();
    if t.quota_exhausted {
        warnings.push(json!({
            "type": "WARNING",
            "time": ts,
            "code": "quota_exhausted",
            "text": format!(
                "NNTP quota exhausted; resets at {} ({}s remaining)",
                t.quota_reset_at_utc.to_rfc3339(),
                t.quota_reset_countdown_secs
            ),
        }));
    }
    if t.failover_active {
        warnings.push(json!({
            "type": "WARNING",
            "time": ts,
            "code": "provider_failover_active",
            "text": "NNTP provider failover active while a higher-priority server is exhausted or unhealthy",
        }));
    }
    for p in &t.providers {
        if p.auth_rejected {
            warnings.push(json!({
                "type": "ERROR",
                "time": ts,
                "code": "provider_auth_rejected",
                "text": format!("NNTP provider '{}' authentication rejected; reload credentials", p.name),
            }));
        } else if p.last_failure_class.as_deref() == Some("tls") {
            warnings.push(json!({
                "type": "ERROR",
                "time": ts,
                "code": "provider_tls_failed",
                "text": format!("NNTP provider '{}' TLS verification failed", p.name),
            }));
        }
    }
    if t.manual_paused {
        warnings.push(json!({
            "type": "INFO",
            "time": ts,
            "code": "manual_pause_active",
            "text": "Queue is manually paused by operator; scheduled resumes will preserve manual pause",
        }));
    } else if t.scheduled_paused {
        warnings.push(json!({
            "type": "INFO",
            "time": ts,
            "code": "scheduled_pause_active",
            "text": format!(
                "Queue is paused by schedule until {}",
                t.next_transition_at_utc
                    .map_or_else(|| "unknown".into(), |dt| dt.to_rfc3339())
            ),
        }));
    }
    json!({ "warnings": warnings })
}

fn render_sab_status(t: &CompatTelemetry) -> Value {
    json!({
        "status": {
            "evaluated_at_utc": t.evaluated_at_utc.to_rfc3339(),
            "paused": t.manual_paused || t.scheduled_paused,
            "pause_state": t.pause_state,
            "pause_source": t.pause_source,
            "manual_paused": t.manual_paused,
            "scheduled_paused": t.scheduled_paused,
            "next_transition_at_utc": t.next_transition_at_utc.map(|dt| dt.to_rfc3339()),
            "next_transition_countdown_secs": t.next_transition_countdown_secs,
            "speed_limit_bytes_per_second": t.speed_limit_bps,
            "quota": {
                "limit_bytes": t.quota_limit_bytes,
                "used_bytes": t.quota_used_bytes,
                "remaining_bytes": t.quota_remaining_bytes,
                "exhausted": t.quota_exhausted,
                "next_reset_at_utc": t.quota_reset_at_utc.to_rfc3339(),
                "reset_countdown_secs": t.quota_reset_countdown_secs,
            },
            "failover_active": t.failover_active,
            "servers": render_sab_server_stats(t)["servers"],
        }
    })
}

fn enrich_nzb_status(body: &mut Value, t: &CompatTelemetry) {
    let Some(res) = body.get_mut("result").and_then(Value::as_object_mut) else {
        return;
    };
    res.insert(
        "DownloadPaused".into(),
        json!(t.manual_paused || t.scheduled_paused),
    );
    res.insert("ManualPaused".into(), json!(t.manual_paused));
    res.insert("ScheduledPaused".into(), json!(t.scheduled_paused));
    res.insert("PauseState".into(), json!(t.pause_state));
    res.insert("PauseSource".into(), json!(t.pause_source));
    res.insert(
        "NextTransitionAtUtc".into(),
        json!(t.next_transition_at_utc.map(|dt| dt.to_rfc3339())),
    );
    res.insert(
        "NextTransitionCountdownSecs".into(),
        json!(t.next_transition_countdown_secs),
    );
    res.insert(
        "DownloadLimit".into(),
        json!(t.speed_limit_bps.unwrap_or(0)),
    );
    res.insert("QuotaLimitBytes".into(), json!(t.quota_limit_bytes));
    res.insert("QuotaUsedBytes".into(), json!(t.quota_used_bytes));
    res.insert("QuotaRemainingBytes".into(), json!(t.quota_remaining_bytes));
    res.insert("QuotaExhausted".into(), json!(t.quota_exhausted));
    res.insert(
        "QuotaResetAtUtc".into(),
        json!(t.quota_reset_at_utc.to_rfc3339()),
    );
    res.insert(
        "QuotaResetCountdownSecs".into(),
        json!(t.quota_reset_countdown_secs),
    );
    res.insert("FailoverActive".into(), json!(t.failover_active));
}

fn enrich_nzb_listgroups(body: &mut Value, t: &CompatTelemetry) {
    let Some(rows) = body.get_mut("result").and_then(Value::as_array_mut) else {
        return;
    };
    for row in rows {
        if let Some(obj) = row.as_object_mut() {
            obj.insert("PauseState".into(), json!(t.pause_state));
            obj.insert("PauseSource".into(), json!(t.pause_source));
            obj.insert("QuotaExhausted".into(), json!(t.quota_exhausted));
        }
    }
}

fn render_nzb_server_volumes(t: &CompatTelemetry) -> Value {
    let volumes: Vec<Value> = t
        .providers
        .iter()
        .enumerate()
        .map(|(i, p)| {
            json!({
                "ServerID": i + 1,
                "ServerName": p.name,
                "Priority": p.priority,
                "TotalSizeLo": p.used_bytes as u32,
                "TotalSizeHi": (p.used_bytes >> 32) as u32,
                "TotalSizeMB": p.used_bytes >> 20,
                "QuotaWindow": p.window,
                "QuotaLimitBytes": p.limit_bytes,
                "QuotaUsedBytes": p.used_bytes,
                "QuotaRemainingBytes": p.remaining_bytes,
                "QuotaExhausted": p.exhausted,
                "WindowStartUtc": p.window_start_utc.to_rfc3339(),
                "NextResetAtUtc": p.next_reset_at_utc.to_rfc3339(),
                "ResetCountdownSecs": p.reset_countdown_secs,
                "FailoverEligible": p.failover_eligible,
                "AuthRejected": p.auth_rejected,
                "LastFailureClass": p.last_failure_class,
            })
        })
        .collect();
    json!({ "result": volumes })
}

fn evaluate_rss_preview(
    req: &RssPreviewRequest,
    now: chrono::DateTime<chrono::Utc>,
    driver: UsenetQueueDriver,
) -> monarr_core::Result<Value> {
    let report = evaluate_rss_preview_report(req, now)?;
    Ok(match driver {
        UsenetQueueDriver::Sabnzbd => json!({ "rss_preview": report }),
        UsenetQueueDriver::Nzbget => json!({ "result": report }),
    })
}

fn evaluate_rss_preview_report(
    req: &RssPreviewRequest,
    now: chrono::DateTime<chrono::Utc>,
) -> monarr_core::Result<Value> {
    use monarr_core::MonarrError;

    if req.rules.len() > MAX_PREVIEW_RULES || req.items.len() > MAX_PREVIEW_ITEMS {
        return Err(MonarrError::Parse("RSS preview exceeds bounds".into()));
    }

    enum Matcher {
        Any,
        Sub { needle: String, cs: bool },
        Re(regex::Regex),
    }

    struct Compiled<'a> {
        idx: usize,
        rule: &'a RssPreviewRuleInput,
        action: &'static str,
        matcher: Matcher,
    }

    let mut compiled = Vec::with_capacity(req.rules.len());
    for (idx, rule) in req.rules.iter().enumerate() {
        if !rule.enabled {
            continue;
        }
        if rule.name.trim().is_empty() {
            return Err(MonarrError::Parse("RSS filter rule requires name".into()));
        }
        let action = match rule.action.to_ascii_lowercase().as_str() {
            "accept" => "accept",
            "reject" => "reject",
            "require" => "require",
            _ => return Err(MonarrError::Parse("invalid RSS filter action".into())),
        };
        if rule
            .min_size_bytes
            .zip(rule.max_size_bytes)
            .is_some_and(|(min, max)| min > max)
        {
            return Err(MonarrError::Parse("RSS filter min_size > max_size".into()));
        }
        let matcher = match rule.pattern.as_deref() {
            None | Some("") => Matcher::Any,
            Some(pat) => {
                if pat.len() > MAX_PREVIEW_PATTERN_BYTES {
                    return Err(MonarrError::Parse("RSS pattern exceeds byte limit".into()));
                }
                match rule.match_kind.to_ascii_lowercase().as_str() {
                    "substring" => Matcher::Sub {
                        needle: pat.to_owned(),
                        cs: rule.case_sensitive,
                    },
                    "regex" => {
                        let re = regex::RegexBuilder::new(pat)
                            .case_insensitive(!rule.case_sensitive)
                            .size_limit(64 * 1024)
                            .dfa_size_limit(64 * 1024)
                            .build()
                            .map_err(|_| MonarrError::Parse("invalid RSS regex".into()))?;
                        Matcher::Re(re)
                    }
                    _ => return Err(MonarrError::Parse("invalid RSS match_kind".into())),
                }
            }
        };
        compiled.push(Compiled {
            idx,
            rule,
            action,
            matcher,
        });
    }

    let rule_matches = |c: &Compiled<'_>, item: &RssPreviewItemInput| -> bool {
        if !c.rule.categories.is_empty()
            && !c
                .rule
                .categories
                .iter()
                .any(|cat| cat.eq_ignore_ascii_case(item.category.trim()))
        {
            return false;
        }
        if c.rule
            .min_size_bytes
            .is_some_and(|min| item.size_bytes.is_none_or(|s| s < min))
        {
            return false;
        }
        if c.rule
            .max_size_bytes
            .is_some_and(|max| item.size_bytes.is_none_or(|s| s > max))
        {
            return false;
        }
        if let Some(max_age) = c.rule.max_age_secs {
            let Some(published) = item.published_at_utc else {
                return false;
            };
            let age = (now - published).num_seconds();
            if age < 0 || (age as u64) > max_age {
                return false;
            }
        }
        match &c.matcher {
            Matcher::Any => true,
            Matcher::Sub { needle, cs: true } => item.title.contains(needle.as_str()),
            Matcher::Sub { needle, cs: false } => item
                .title
                .to_ascii_lowercase()
                .contains(&needle.to_ascii_lowercase()),
            Matcher::Re(re) => re.is_match(&item.title),
        }
    };

    let mut out = Vec::with_capacity(req.items.len());
    let (mut accepted, mut rejected, mut held) = (0usize, 0usize, 0usize);
    for item in &req.items {
        if let Some(req_fail) = compiled
            .iter()
            .find(|c| c.action == "require" && !rule_matches(c, item))
        {
            rejected += 1;
            out.push(json!({
                "item_id": item.id,
                "title": item.title,
                "decision": "reject",
                "matched_rule_index": req_fail.idx,
                "matched_rule_name": req_fail.rule.name,
                "reason": format!("failed require rule '{}'", req_fail.rule.name),
            }));
            continue;
        }
        match compiled
            .iter()
            .find(|c| matches!(c.action, "accept" | "reject") && rule_matches(c, item))
        {
            Some(hit) if hit.action == "accept" => {
                accepted += 1;
                out.push(json!({
                    "item_id": item.id,
                    "title": item.title,
                    "decision": "accept",
                    "matched_rule_index": hit.idx,
                    "matched_rule_name": hit.rule.name,
                    "reason": format!("accepted by rule '{}'", hit.rule.name),
                }));
            }
            Some(hit) => {
                rejected += 1;
                out.push(json!({
                    "item_id": item.id,
                    "title": item.title,
                    "decision": "reject",
                    "matched_rule_index": hit.idx,
                    "matched_rule_name": hit.rule.name,
                    "reason": format!("rejected by rule '{}'", hit.rule.name),
                }));
            }
            None => {
                held += 1;
                out.push(json!({
                    "item_id": item.id,
                    "title": item.title,
                    "decision": "hold",
                    "matched_rule_index": Value::Null,
                    "matched_rule_name": Value::Null,
                    "reason": "no accept or reject rule matched",
                }));
            }
        }
    }

    Ok(json!({
        "dry_run": true,
        "evaluated_at_utc": now.to_rfc3339(),
        "total": req.items.len(),
        "accepted": accepted,
        "rejected": rejected,
        "held": held,
        "items": out,
    }))
}

fn validate_safe_sorting_value(field: &str, raw: &str) -> monarr_core::Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 200
        || trimmed == "."
        || trimmed == ".."
        || trimmed.starts_with('.')
        || trimmed.contains("..")
        || trimmed.contains(['/', '\\', ':', '*', '?', '<', '>', '|', '"', '\0'])
        || trimmed.chars().any(char::is_control)
    {
        return Err(monarr_core::MonarrError::Parse(format!(
            "unsafe sorting value for '{field}'"
        )));
    }
    Ok(trimmed.to_owned())
}

async fn load_allowed_sorting_roots(st: &WebAppState) -> Vec<std::path::PathBuf> {
    let mut raw_roots = Vec::new();
    if let Ok(cfg_val) = st.control.get_redacted_config().await {
        for ptr in ["/storage/media_roots", "/storage/download_roots"] {
            if let Some(arr) = cfg_val.pointer(ptr).and_then(Value::as_array) {
                for p in arr.iter().filter_map(Value::as_str) {
                    let trimmed = p.trim();
                    if !trimmed.is_empty() {
                        raw_roots.push(std::path::PathBuf::from(trimmed));
                    }
                }
            }
        }
    }
    tokio::task::spawn_blocking(move || {
        let mut canonical = Vec::new();
        for r in raw_roots {
            if let Ok(c) = std::fs::canonicalize(&r) {
                if !canonical.contains(&c) {
                    canonical.push(c);
                }
            }
        }
        canonical
    })
    .await
    .unwrap_or_default()
}

async fn evaluate_sorting_preview_report_confined(
    req: SortingPreviewRequest,
    allowed_roots: Vec<std::path::PathBuf>,
) -> monarr_core::Result<Value> {
    tokio::task::spawn_blocking(move || evaluate_sorting_preview_report(&req, &allowed_roots))
        .await
        .map_err(|e| {
            monarr_core::MonarrError::Internal(format!("sorting preview worker failed: {e}"))
        })?
}

fn evaluate_sorting_preview_report(
    req: &SortingPreviewRequest,
    allowed_roots: &[std::path::PathBuf],
) -> monarr_core::Result<Value> {
    use chrono::Datelike;
    use monarr_core::MonarrError;
    use std::path::{Component, Path, PathBuf};

    if req.name.trim().is_empty()
        || req.name.len() > 128
        || req.template.trim().is_empty()
        || req.template.len() > 512
    {
        return Err(MonarrError::Parse(
            "sorting preview requires bounded name and template".into(),
        ));
    }
    let kind = match req.kind.to_ascii_lowercase().as_str() {
        "series" => "series",
        "movie" => "movie",
        "daily_dated" => "daily_dated",
        _ => return Err(MonarrError::Parse("invalid sorting kind".into())),
    };
    let root = PathBuf::from(req.approved_root.trim());
    if !root.is_absolute()
        || root.as_os_str().is_empty()
        || root
            .components()
            .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
    {
        return Err(MonarrError::Parse("unsafe approved_root".into()));
    }
    // COMPAT-P1-09: Confine approved_root inside configured storage roots BEFORE inspecting
    // leaf existence/type so callers cannot probe host paths as an oracle.
    if allowed_roots.is_empty() {
        return Err(MonarrError::Policy(
            "approved_root is outside configured storage roots".into(),
        ));
    }
    let resolved_root = {
        let mut cursor = root.as_path();
        let mut matched_root = None;
        loop {
            if let Ok(canon) = std::fs::canonicalize(cursor) {
                if allowed_roots.iter().any(|ar| canon.starts_with(ar)) {
                    let tail = root.strip_prefix(cursor).unwrap_or_else(|_| Path::new(""));
                    matched_root = Some(canon.join(tail));
                }
                break;
            }
            match cursor.parent() {
                Some(p) if p != cursor => cursor = p,
                _ => break,
            }
        }
        matched_root.ok_or_else(|| {
            MonarrError::Policy("approved_root is outside configured storage roots".into())
        })?
    };
    if let Ok(meta) = std::fs::symlink_metadata(&resolved_root) {
        if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
            return Err(MonarrError::Parse(
                "approved_root must be a real directory".into(),
            ));
        }
        if resolved_root.canonicalize().ok().as_deref() != Some(resolved_root.as_path()) {
            return Err(MonarrError::Parse("approved_root symlink escape".into()));
        }
    }
    let root = resolved_root;

    let title = validate_safe_sorting_value("title", &req.title)?;
    let ext = req.extension.trim().trim_start_matches('.');
    if ext.is_empty() || ext.len() > 10 || !ext.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return Err(MonarrError::Parse("unsafe sorting extension".into()));
    }
    let ext = ext.to_ascii_lowercase();
    let parsed_date = req
        .air_date
        .as_deref()
        .map(|s| chrono::NaiveDate::parse_from_str(s.trim(), "%Y-%m-%d"))
        .transpose()
        .map_err(|_| MonarrError::Parse("invalid sorting air_date".into()))?;
    if kind == "series" && (req.season.is_none() || req.episode.is_none()) {
        return Err(MonarrError::Parse(
            "series sorting requires season and episode".into(),
        ));
    }
    if kind == "daily_dated" && parsed_date.is_none() {
        return Err(MonarrError::Parse(
            "daily_dated sorting requires air_date".into(),
        ));
    }

    let tpl = req.template.trim();
    if tpl.starts_with(['/', '\\']) || tpl.contains('\\') || tpl.chars().any(char::is_control) {
        return Err(MonarrError::Parse("unsafe sorting template".into()));
    }
    let mut rendered = String::with_capacity(tpl.len() + 64);
    let mut chars = tpl.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '{' => {
                let mut token = String::new();
                let mut closed = false;
                for c in chars.by_ref() {
                    if c == '}' {
                        closed = true;
                        break;
                    }
                    if c == '{' {
                        return Err(MonarrError::Parse("nested token brace".into()));
                    }
                    token.push(c);
                }
                if !closed || token.is_empty() {
                    return Err(MonarrError::Parse("unclosed token brace".into()));
                }
                let val = match token.as_str() {
                    "title" => title.clone(),
                    "year" => req
                        .year
                        .map(|y| y.to_string())
                        .ok_or_else(|| MonarrError::Parse("missing year".into()))?,
                    "season" => req
                        .season
                        .map(|s| s.to_string())
                        .ok_or_else(|| MonarrError::Parse("missing season".into()))?,
                    "season:02" => req
                        .season
                        .map(|s| format!("{s:02}"))
                        .ok_or_else(|| MonarrError::Parse("missing season".into()))?,
                    "episode" => req
                        .episode
                        .map(|e| e.to_string())
                        .ok_or_else(|| MonarrError::Parse("missing episode".into()))?,
                    "episode:02" => req
                        .episode
                        .map(|e| format!("{e:02}"))
                        .ok_or_else(|| MonarrError::Parse("missing episode".into()))?,
                    "episode_title" => validate_safe_sorting_value(
                        "episode_title",
                        req.episode_title
                            .as_deref()
                            .ok_or_else(|| MonarrError::Parse("missing episode_title".into()))?,
                    )?,
                    "date" => parsed_date
                        .map(|d| d.format("%Y-%m-%d").to_string())
                        .ok_or_else(|| MonarrError::Parse("missing air_date".into()))?,
                    "date_year" => parsed_date
                        .map(|d| format!("{:04}", d.year()))
                        .ok_or_else(|| MonarrError::Parse("missing air_date".into()))?,
                    "date_month" => parsed_date
                        .map(|d| format!("{:02}", d.month()))
                        .ok_or_else(|| MonarrError::Parse("missing air_date".into()))?,
                    "date_day" => parsed_date
                        .map(|d| format!("{:02}", d.day()))
                        .ok_or_else(|| MonarrError::Parse("missing air_date".into()))?,
                    "quality" => validate_safe_sorting_value(
                        "quality",
                        req.quality
                            .as_deref()
                            .ok_or_else(|| MonarrError::Parse("missing quality".into()))?,
                    )?,
                    "ext" => ext.clone(),
                    _ => return Err(MonarrError::Parse("unknown sorting token".into())),
                };
                rendered.push_str(&val);
            }
            '}' => return Err(MonarrError::Parse("unmatched token brace".into())),
            other => rendered.push(other),
        }
    }

    let segments: Vec<&str> = rendered.split('/').collect();
    if segments.is_empty() || segments.len() > 16 || rendered.len() > 2048 {
        return Err(MonarrError::Parse("sorting path depth exceeded".into()));
    }
    for seg in &segments {
        let has_drive =
            seg.len() >= 2 && seg.as_bytes()[0].is_ascii_alphabetic() && seg.as_bytes()[1] == b':';
        if seg.is_empty()
            || seg.len() > 255
            || *seg == "."
            || *seg == ".."
            || seg.starts_with('.')
            || seg.ends_with([' ', '.'])
            || has_drive
            || seg.contains(['\\', ':', '*', '?', '<', '>', '|', '"', '\0'])
            || seg.chars().any(char::is_control)
        {
            return Err(MonarrError::Parse("unsafe sorting path segment".into()));
        }
    }

    let rel = Path::new(&rendered);
    if !rel.components().all(|c| matches!(c, Component::Normal(_))) {
        return Err(MonarrError::Parse("sorting traversal rejected".into()));
    }
    let resolved = root.join(rel);
    if !resolved.starts_with(&root) {
        return Err(MonarrError::Parse(
            "sorting path escaped approved_root".into(),
        ));
    }
    let mut cursor = root.clone();
    for seg in &segments {
        cursor.push(seg);
        if std::fs::symlink_metadata(&cursor).is_ok_and(|meta| meta.file_type().is_symlink()) {
            return Err(MonarrError::Parse("sorting path traverses symlink".into()));
        }
    }

    Ok(json!({
        "rule_name": req.name,
        "kind": kind,
        "relative_path": rendered,
        "resolved_path": resolved,
        "approved_root": root,
        "safe": true,
    }))
}

const GZIP: &[u8] = &[0x1f, 0x8b];

// Both protocols hash the original NZB bytes. A single checked gzip member
// is a transport encoding and must never affect the durable queue identity.
fn gunzip(packed: &[u8]) -> Parsed<Vec<u8>> {
    let mut input = flate2::bufread::GzDecoder::new(packed);
    let mut buf = [0; 32 * 1024];
    let mut output = Vec::new();
    loop {
        let n = input.read(&mut buf).map_err(|_| BAD)?;
        if n == 0 {
            break;
        }
        if n > MAX_UPLOAD - output.len() {
            return Err(LARGE);
        }
        output.extend_from_slice(&buf[..n]);
    }
    if output.is_empty() || output.starts_with(GZIP) || !input.into_inner().is_empty() {
        return Err(BAD);
    }
    Ok(output)
}

fn media_type(headers: &HeaderMap) -> Parsed<&str> {
    let mut types = headers.get_all(header::CONTENT_TYPE).iter();
    let first = types.next().and_then(|v| v.to_str().ok()).ok_or(BAD)?;
    if types.next().is_some() {
        return Err(BAD);
    }
    Ok(first.split(';').next().unwrap_or_default().trim())
}

fn upload_title(name: &str) -> &str {
    name.strip_suffix(".nzb.gz")
        .or_else(|| name.strip_suffix(".nzb"))
        .unwrap_or(name)
}

// Only the opaque token generated by the submitting adapter is reflected.
// Real NZB filenames and arbitrary display names may contain credentials.
fn marker(name: &str) -> Option<String> {
    upload_title(name)
        .strip_prefix("monarr_")
        .filter(|s| {
            s.len() == 32
                && s.bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        })
        .map(str::to_owned)
}

fn valid_key(provided: Option<String>, key: &SecretString) -> Parsed<()> {
    if provided.map(SecretString::new).as_ref() != Some(key) {
        return Err(UNAUTHORIZED);
    }
    Ok(())
}

fn sab_id(input: &str) -> Parsed<i32> {
    sab_numeric_id(input, "SABnzbd_nzo_")
}

fn sab_priority(value: &str) -> Parsed<i32> {
    match value {
        "-1" => Ok(-1),
        "0" => Ok(0),
        "1" => Ok(1),
        "2" => Ok(2),
        _ => Err(BAD),
    }
}

fn sab_destination(value: &str) -> Parsed<UsenetSabDestination> {
    if !value.bytes().all(|b| b.is_ascii_digit()) {
        return sab_id(value).map(UsenetSabDestination::Id);
    }
    let index = value.parse::<usize>().map_err(|_| BAD)?;
    if index >= MAX_QUEUE_ROWS {
        return Err(BAD);
    }
    Ok(UsenetSabDestination::Index(index))
}

fn sab_numeric_id(input: &str, prefix: &str) -> Parsed<i32> {
    let id = input
        .strip_prefix(prefix)
        .and_then(|v| v.parse::<i32>().ok())
        .filter(|v| *v > 0)
        .ok_or(BAD)?;
    if input != format!("{prefix}{id}") {
        return Err(BAD);
    }
    Ok(id)
}

fn check_move_ids(ids: &[i32]) -> Parsed<()> {
    let mut seen = std::collections::BTreeSet::new();
    if ids.is_empty() || ids.len() > 256 || ids.iter().any(|&id| id <= 0 || !seen.insert(id)) {
        return Err(BAD);
    }
    Ok(())
}

fn file_move(group: Option<i32>, ids: Vec<i32>, movement: UsenetFileMove) -> Parsed<Command> {
    check_move_ids(&ids)?;
    Ok(Command::MoveFiles {
        group,
        ids,
        movement,
    })
}

fn sab_file_move(fields: &mut Fields) -> Parsed<Command> {
    let group = sab_id(&fields.remove("value").ok_or(BAD)?)?;
    let ids = fields
        .remove("nzf_ids")
        .ok_or(BAD)?
        .split(',')
        .take(257)
        .map(|s| sab_numeric_id(s.trim(), "SABnzbd_nzf_"))
        .collect::<Parsed<Vec<_>>>()?;
    let name = fields.remove("name").ok_or(BAD)?.to_ascii_lowercase();
    let size = fields
        .remove("size")
        .map(|s| s.parse::<i32>().map_err(|_| BAD))
        .transpose()?;
    let movement = match name.as_str() {
        "top" => UsenetFileMove::Top,
        "bottom" => UsenetFileMove::Bottom,
        "up" | "down" => {
            let n = size.filter(|n| *n > 0).ok_or(BAD)?;
            UsenetFileMove::Offset(if name == "up" { -n } else { n })
        }
        _ => return Err(BAD),
    };
    file_move(Some(group), ids, movement)
}

// SABnzbd 5.1 queue/history selectors. An explicit empty list or a bad ID
// must never broaden the request into an unfiltered queue.
fn sab_filters(fields: &mut Fields, history: bool) -> Parsed<UsenetQueueFilters> {
    let mut filters = UsenetQueueFilters::default();
    let categories = fields.remove("cat").or_else(|| fields.remove("category"));
    let values = [
        ("cat", categories),
        ("nzo_ids", fields.remove("nzo_ids")),
        ("status", fields.remove("status")),
    ];
    for (field, value) in values {
        let Some(value) = value else { continue };
        for (i, item) in value.split(',').enumerate() {
            if i >= 256 || item.is_empty() || item.len() > 32 {
                return Err(BAD);
            }
            match field {
                "cat" if item == "*" => {
                    filters.categories.insert(String::new());
                }
                "cat"
                    if item
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-')) =>
                {
                    filters.categories.insert(item.to_owned());
                }
                "nzo_ids" => {
                    filters.ids.insert(sab_id(item)?);
                }
                "status" if item.bytes().all(|c| c.is_ascii_alphabetic()) => {
                    filters.statuses.insert(item.to_owned());
                }
                _ => return Err(BAD),
            }
        }
    }
    if history {
        match fields.remove("failed_only").as_deref() {
            None | Some("0") => {}
            Some("1") if filters.statuses.iter().all(|s| s == "Failed") => {
                filters.statuses.insert("Failed".to_owned());
            }
            _ => return Err(BAD),
        }
    }
    Ok(filters)
}

fn output(id: i32, name: &str, info_hash: String) -> Parsed<Command> {
    if id <= 0
        || info_hash.len() != 40
        || !info_hash
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    {
        return Err(BAD);
    }
    Ok(Command::Output {
        id,
        marker: marker(name).ok_or(BAD)?,
        info_hash,
    })
}

fn handoff_requested(req: &Request) -> Parsed<bool> {
    let mut values = req
        .headers()
        .get_all(monarr_core::USENET_HANDOFF_HEADER)
        .iter();
    match (values.next(), values.next()) {
        (None, None) => Ok(false),
        (Some(v), None) if v == "1" => Ok(true),
        _ => Err(BAD),
    }
}

async fn sab_parse_op(req: Request, key: &SecretString) -> Parsed<CompatOp> {
    let verified_handoff = handoff_requested(&req)?;
    let mut fields = Fields::new();
    let mut upload = None;
    let mut filename_marker = None;
    let mut named_upload = false;
    match media_type(req.headers())? {
        "application/x-www-form-urlencoded" => {
            let data = to_bytes(req.into_body(), MAX_FIELDS)
                .await
                .map_err(|_| LARGE)?;
            for (k, v) in url::form_urlencoded::parse(&data) {
                if fields.len() >= 16 || fields.insert(k.into_owned(), v.into_owned()).is_some() {
                    return Err(BAD);
                }
            }
        }
        "multipart/form-data" => {
            let mut parts = Multipart::from_request(req, &()).await.map_err(|_| BAD)?;
            while let Some(mut field) = parts.next_field().await.map_err(|e| e.status())? {
                let name = field.name().ok_or(BAD)?.to_owned();
                if name.len() > 32 || fields.len() >= 16 || fields.contains_key(&name) {
                    return Err(BAD);
                }
                // SAB uses "name" for both the uploaded NZB and a text action.
                // A named file must never be interpreted as a queue command.
                let is_name = name == "name";
                let has_filename = field.file_name().is_some();
                let can_upload = is_name && (has_filename || fields.contains_key("apikey"));
                if is_name {
                    if upload.is_some() {
                        return Err(BAD);
                    }
                    if can_upload {
                        valid_key(fields.get("apikey").cloned(), key)?;
                    }
                    filename_marker = field.file_name().and_then(marker);
                } else if has_filename {
                    return Err(BAD);
                }
                let max = match name.as_str() {
                    "name" if can_upload => MAX_UPLOAD,
                    "nzf_ids" | "rules" | "items" => MAX_FIELDS,
                    _ => 1024,
                };
                let mut data = Vec::new();
                while let Some(bytes) = field.chunk().await.map_err(|e| e.status())? {
                    if bytes.len() > max - data.len() {
                        return Err(LARGE);
                    }
                    data.extend_from_slice(&bytes);
                }
                if can_upload {
                    named_upload = has_filename;
                    upload = Some(data);
                } else {
                    fields.insert(name, String::from_utf8(data).map_err(|_| BAD)?);
                }
            }
        }
        _ => return Err(StatusCode::UNSUPPORTED_MEDIA_TYPE),
    }
    valid_key(fields.remove("apikey"), key)?;
    if fields.remove("output").is_some_and(|s| s != "json") {
        return Err(BAD);
    }
    let mode = fields.remove("mode").ok_or(BAD)?;
    // Mode may follow the action in a multipart form. Resolve the
    // overloaded field only after checking all fields and the API key.
    if !named_upload
        && matches!(
            mode.as_str(),
            "move_nzf_bulk" | "queue" | "config" | "sorting_preview"
        )
    {
        if let Some(data) = upload.take() {
            if data.len() > 1024 {
                return Err(LARGE);
            }
            fields.insert("name".into(), String::from_utf8(data).map_err(|_| BAD)?);
        }
    }
    let op = match mode.as_str() {
        "version" => CompatOp::Queue(Command::Version),
        "get_cats" => CompatOp::Queue(Command::Categories),
        "get_config" => {
            let section = match fields.remove("section").as_deref() {
                None => None,
                Some("misc") => Some("misc".to_owned()),
                Some("servers") => Some("servers".to_owned()),
                Some("categories") => Some("categories".to_owned()),
                Some(_) => return Err(BAD),
            };
            CompatOp::SabGetConfig { section }
        }
        "server_stats" => CompatOp::SabServerStats,
        "warnings" => CompatOp::SabWarnings,
        "status" => CompatOp::SabStatus,
        "pause" => CompatOp::SabGlobalPause { seconds: None },
        "resume" => CompatOp::SabGlobalResume { clear_manual: true },
        "scheduleresume" => {
            let secs = match fields.remove("value") {
                None => 0u64,
                Some(v) => v.parse::<u64>().map_err(|_| BAD)?,
            };
            if secs > MAX_SCHEDULE_SECS {
                return Err(BAD);
            }
            if secs == 0 {
                CompatOp::SabGlobalResume {
                    clear_manual: false,
                }
            } else {
                CompatOp::SabGlobalPause {
                    seconds: Some(secs),
                }
            }
        }
        "config" => match fields.remove("name").as_deref() {
            Some("set_pause") => {
                let mins = fields
                    .remove("value")
                    .ok_or(BAD)?
                    .parse::<u64>()
                    .map_err(|_| BAD)?;
                let secs = mins.checked_mul(60).ok_or(BAD)?;
                if secs > MAX_SCHEDULE_SECS {
                    return Err(BAD);
                }
                if secs == 0 {
                    CompatOp::SabGlobalResume {
                        clear_manual: false,
                    }
                } else {
                    CompatOp::SabGlobalPause {
                        seconds: Some(secs),
                    }
                }
            }
            Some("speedlimit") => {
                let raw = fields.remove("value").ok_or(BAD)?;
                let trimmed = raw.trim();
                if trimmed.is_empty() || trimmed == "0" || trimmed == "0%" {
                    CompatOp::SabSetSpeedLimit {
                        bytes_per_second: None,
                    }
                } else if let Some(pct_str) = trimmed.strip_suffix('%') {
                    let pct = pct_str.trim().parse::<u8>().map_err(|_| BAD)?;
                    if pct > 100 {
                        return Err(BAD);
                    }
                    CompatOp::SabSetSpeedLimitPercent { percent: pct }
                } else {
                    let lower = trimmed.to_ascii_lowercase();
                    let (num_str, mult): (&str, u64) = if let Some(n) = lower
                        .strip_suffix("gib")
                        .or_else(|| lower.strip_suffix("gb"))
                        .or_else(|| lower.strip_suffix('g'))
                    {
                        (n.trim(), 1024 * 1024 * 1024)
                    } else if let Some(n) = lower
                        .strip_suffix("mib")
                        .or_else(|| lower.strip_suffix("mb"))
                        .or_else(|| lower.strip_suffix('m'))
                    {
                        (n.trim(), 1024 * 1024)
                    } else if let Some(n) = lower
                        .strip_suffix("kib")
                        .or_else(|| lower.strip_suffix("kb"))
                        .or_else(|| lower.strip_suffix('k'))
                    {
                        (n.trim(), 1024)
                    } else {
                        (lower.as_str(), 1)
                    };
                    let val = num_str.parse::<u64>().map_err(|_| BAD)?;
                    let bps = val.checked_mul(mult).ok_or(BAD)?;
                    if bps > MAX_SPEED_LIMIT_BPS {
                        return Err(BAD);
                    }
                    CompatOp::SabSetSpeedLimit {
                        bytes_per_second: (bps > 0).then_some(bps),
                    }
                }
            }
            _ => return Err(BAD),
        },
        "rss_preview" => {
            let rules_raw = fields.remove("rules").ok_or(BAD)?;
            let items_raw = fields.remove("items").ok_or(BAD)?;
            let rules: Vec<RssPreviewRuleInput> =
                serde_json::from_str(&rules_raw).map_err(|_| BAD)?;
            let items: Vec<RssPreviewItemInput> =
                serde_json::from_str(&items_raw).map_err(|_| BAD)?;
            CompatOp::RssPreview(RssPreviewRequest { rules, items })
        }
        "sorting_preview" => {
            let parse_opt_u16 = |val: Option<String>| -> Parsed<Option<u16>> {
                val.map(|s| s.parse::<u16>().map_err(|_| BAD)).transpose()
            };
            let parse_opt_u32 = |val: Option<String>| -> Parsed<Option<u32>> {
                val.map(|s| s.parse::<u32>().map_err(|_| BAD)).transpose()
            };
            let req = SortingPreviewRequest {
                name: fields.remove("name").ok_or(BAD)?,
                kind: fields.remove("kind").ok_or(BAD)?,
                template: fields.remove("template").ok_or(BAD)?,
                approved_root: fields.remove("approved_root").ok_or(BAD)?,
                title: fields.remove("title").ok_or(BAD)?,
                extension: fields.remove("extension").ok_or(BAD)?,
                year: parse_opt_u16(fields.remove("year"))?,
                season: parse_opt_u32(fields.remove("season"))?,
                episode: parse_opt_u32(fields.remove("episode"))?,
                episode_title: fields.remove("episode_title"),
                air_date: fields.remove("air_date"),
                quality: fields.remove("quality"),
            };
            CompatOp::SortingPreview(req)
        }
        "get_files" => CompatOp::Queue(Command::Files {
            group: Some(sab_id(&fields.remove("value").ok_or(BAD)?)?),
            range: None,
        }),
        "move_nzf_bulk" => CompatOp::Queue(sab_file_move(&mut fields)?),
        "switch" => CompatOp::Queue(Command::SabSwitch {
            id: sab_id(&fields.remove("value").ok_or(BAD)?)?,
            destination: sab_destination(&fields.remove("value2").ok_or(BAD)?)?,
        }),
        "monarr_output" => CompatOp::Queue(output(
            sab_id(&fields.remove("nzo_id").ok_or(BAD)?)?,
            &fields.remove("marker").ok_or(BAD)?,
            fields.remove("info_hash").ok_or(BAD)?,
        )?),
        "queue" if fields.get("name").is_some_and(|n| n == "sort") => {
            fields.remove("name");
            let field = match fields
                .remove("sort")
                .ok_or(BAD)?
                .to_ascii_lowercase()
                .as_str()
            {
                "name" => UsenetSabSort::Name,
                "bytes" | "size" => UsenetSabSort::Size,
                "avg_age" => UsenetSabSort::AverageAge,
                "remaining" => UsenetSabSort::RemainingFraction,
                "remaining_bytes" => UsenetSabSort::RemainingBytes,
                _ => return Err(BAD),
            };
            let descending = match fields
                .remove("dir")
                .unwrap_or_default()
                .to_ascii_lowercase()
                .as_str()
            {
                "" | "asc" => false,
                "desc" => true,
                _ => return Err(BAD),
            };
            CompatOp::Queue(Command::SabSort { field, descending })
        }
        "queue" if fields.contains_key("name") => {
            let id = sab_id(&fields.remove("value").ok_or(BAD)?)?;
            CompatOp::Queue(match fields.remove("name").as_deref() {
                Some("pause") => Command::Toggle { id, paused: true },
                Some("resume") => Command::Toggle { id, paused: false },
                Some("priority") => Command::SabPriority {
                    id,
                    priority: sab_priority(&fields.remove("value2").ok_or(BAD)?)?,
                },
                _ => return Err(BAD),
            })
        }
        "queue" => CompatOp::SabQueueEnriched(sab_list_command(false, &mut fields)?),
        "history" => CompatOp::Queue(sab_list_command(true, &mut fields)?),
        "addfile" => {
            let bytes = upload.take().filter(|data| !data.is_empty()).ok_or(BAD)?;
            let marker = match fields.remove("nzbname") {
                Some(name) => {
                    // A display name must not override a peer's upload identity.
                    let named = marker(&name);
                    if filename_marker.is_some() && named != filename_marker {
                        return Err(BAD);
                    }
                    named
                }
                None => filename_marker,
            };
            CompatOp::Queue(sab_addfile_command(
                &mut fields,
                bytes,
                marker,
                verified_handoff,
            )?)
        }
        _ => return Err(BAD),
    };
    if !fields.is_empty() || upload.is_some() {
        return Err(BAD);
    }
    Ok(op)
}

#[cfg(test)]
async fn sab(req: Request, key: &SecretString) -> Parsed<Command> {
    match sab_parse_op(req, key).await? {
        CompatOp::Queue(cmd) | CompatOp::SabQueueEnriched(cmd) => Ok(cmd),
        CompatOp::SabGetConfig { section: None } => Ok(Command::Categories),
        _ => Err(BAD),
    }
}

fn sab_list_command(history: bool, fields: &mut Fields) -> Parsed<Command> {
    let number = |value: Option<String>, default| {
        value.map_or(Ok(default), |s| s.parse::<usize>().map_err(|_| BAD))
    };
    let start = number(fields.remove("start"), 0)?;
    let limit = number(
        fields.remove("limit"),
        if history { MAX_QUEUE_ROWS } else { 0 },
    )?;
    if start > MAX_QUEUE_ROWS || limit > MAX_QUEUE_ROWS || (history && limit == 0) {
        return Err(BAD);
    }
    // SABnzbd queue_info applies the offset only with a nonzero
    // limit. Keep the native ceiling and all visibility filters.
    let (start, limit) = if limit == 0 {
        (0, MAX_QUEUE_ROWS)
    } else {
        (start, limit)
    };
    Ok(Command::List {
        history,
        start,
        limit,
        filters: sab_filters(fields, history)?,
    })
}

fn sab_addfile_command(
    fields: &mut Fields,
    bytes: Vec<u8>,
    marker: Option<String>,
    verified_handoff: bool,
) -> Parsed<Command> {
    let mut category = fields.remove("cat").unwrap_or_default();
    if category == "*" {
        category.clear();
    }
    let (paused, priority) = match fields.remove("priority").as_deref() {
        Some("-2") => (true, 0),
        Some(value) => (false, sab_priority(value)?),
        None => (false, 0),
    };
    if marker.is_none() && !verified_handoff {
        Ok(Command::AppendSab {
            bytes,
            category,
            paused,
            priority,
        })
    } else {
        if priority != 0 {
            return Err(BAD);
        }
        Ok(Command::Append {
            bytes,
            category,
            paused,
            marker,
            verified_handoff,
            duplicate: None,
        })
    }
}

fn render_sab_get_config(body: &Value) -> Value {
    let categories = body
        .get("categories")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(|name| json!({ "name": name }))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    json!({
        "config": {
            "misc": {},
            "categories": categories,
        }
    })
}

fn render_sab_get_config_misc(t: &CompatTelemetry) -> Value {
    json!({
        "config": {
            "misc": {
                "evaluated_at_utc": t.evaluated_at_utc.to_rfc3339(),
                "bandwidth_max": t.speed_limit_bps.unwrap_or(0),
                "paused": t.manual_paused || t.scheduled_paused,
                "pause_state": t.pause_state,
                "pause_source": t.pause_source,
                "manual_paused": t.manual_paused,
                "scheduled_paused": t.scheduled_paused,
                "next_transition_at_utc": t.next_transition_at_utc.map(|dt| dt.to_rfc3339()),
                "next_transition_countdown_secs": t.next_transition_countdown_secs,
                "quota_size": t.quota_limit_bytes.unwrap_or(0),
                "quota_used_bytes": t.quota_used_bytes,
                "quota_remaining_bytes": t.quota_remaining_bytes,
                "quota_exhausted": t.quota_exhausted,
                "quota_reset_at_utc": t.quota_reset_at_utc.to_rfc3339(),
                "quota_reset_countdown_secs": t.quota_reset_countdown_secs,
                "failover_active": t.failover_active,
            }
        }
    })
}

fn render_sab_get_config_servers(t: &CompatTelemetry) -> Value {
    let servers: Vec<Value> = t
        .providers
        .iter()
        .map(|p| {
            json!({
                "name": p.name,
                "priority": p.priority,
                "quota_window": p.window,
                "quota_limit_bytes": p.limit_bytes,
                "quota_used_bytes": p.used_bytes,
                "quota_remaining_bytes": p.remaining_bytes,
                "quota_exhausted": p.exhausted,
                "window_start_utc": p.window_start_utc.to_rfc3339(),
                "next_reset_at_utc": p.next_reset_at_utc.to_rfc3339(),
                "reset_countdown_secs": p.reset_countdown_secs,
                "failover_eligible": p.failover_eligible,
                "auth_rejected": p.auth_rejected,
                "last_failure_class": p.last_failure_class,
            })
        })
        .collect();
    json!({
        "config": {
            "servers": servers,
        }
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Rpc<'a> {
    #[serde(rename = "jsonrpc", default, deserialize_with = "rpc_version")]
    versioned: bool,
    method: &'a str,
    #[serde(borrow)]
    id: &'a RawValue,
    #[serde(borrow)]
    params: &'a RawValue,
}

fn rpc_version<'de, D: serde::Deserializer<'de>>(de: D) -> Result<bool, D::Error> {
    match <&str>::deserialize(de)? {
        "2.0" => Ok(true),
        _ => Err(serde::de::Error::custom("unsupported RPC version")),
    }
}

struct RpcId {
    value: Value,
    versioned: bool,
}

impl RpcId {
    fn attach(self, body: &mut Value) {
        body["id"] = self.value;
        // NZBGet 26.3 replies with its 1.1 envelope even to a 2.0 request.
        if self.versioned {
            body["version"] = json!("1.1");
        }
    }
}

fn nzb_bytes(data: &str) -> Parsed<Vec<u8>> {
    let bytes = STANDARD.decode(data).map_err(|_| BAD)?;
    if bytes.is_empty() {
        return Err(BAD);
    }
    if bytes.len() > MAX_UPLOAD {
        return Err(LARGE);
    }
    Ok(bytes)
}

// Keep both variants fixed-size. In particular, never expand an upload-sized
// array into a JSON tree or interpret arbitrary post-processing parameters.
fn rpc_append(params: &str, verified_handoff: bool) -> Parsed<Command> {
    type Append<'a> = (
        String,
        &'a str,
        String,
        i32,
        bool,
        bool,
        String,
        i32,
        &'a str,
        bool,
        [(); 0],
    );
    if let Ok((name, data, category, prio, top, paused, dupe, score, mode, auto, _)) =
        serde_json::from_str::<Append>(params)
    {
        let mode = match mode {
            "SCORE" => UsenetDuplicateMode::Score,
            "ALL" => UsenetDuplicateMode::All,
            "FORCE" => UsenetDuplicateMode::Force,
            _ => return Err(BAD),
        };
        let marker = marker(&name);
        if auto
            || name.len() > 1024
            || category.len() > 32
            || (verified_handoff && marker.is_none())
        {
            return Err(BAD);
        }
        // A peer's opaque token is an idempotency key. Never let duplicate
        // scoring or FORCE change the job selected by a peer retry.
        let duplicate = if marker.is_some() || name.is_empty() {
            if score != 0
                || prio != 0
                || top
                || mode != UsenetDuplicateMode::Score
                || (!dupe.is_empty()
                    && (marker.is_none() || dupe.strip_prefix("monarr_") != marker.as_deref()))
            {
                return Err(BAD);
            }
            None
        } else {
            let policy = UsenetDuplicatePolicy {
                name: upload_title(&name).to_owned(),
                key: dupe,
                score,
                mode,
                initial_priority: std::num::NonZeroI32::new(prio),
                initial_top: top,
            };
            if !policy.valid() {
                return Err(BAD);
            }
            Some(policy)
        };
        return Ok(Command::Append {
            bytes: nzb_bytes(data)?,
            category,
            paused,
            marker,
            verified_handoff,
            duplicate,
        });
    }

    // Sonarr and Radarr omit AutoCategory and send a single flat pair.
    // The caller ID belongs to the consumer and cannot enable peer handoff.
    type Consumer<'a> = (
        String,
        &'a str,
        &'a str,
        i32,
        bool,
        bool,
        &'a str,
        i32,
        &'a str,
        [&'a str; 2],
    );
    let (name, data, category, prio, top, paused, dupe, score, mode, [key, drone]) =
        serde_json::from_str::<Consumer>(params).map_err(|_| BAD)?;
    let title = name.strip_suffix(".nzb").ok_or(BAD)?;
    if verified_handoff
        || !(-100..=100).contains(&prio)
        || top
        || !dupe.is_empty()
        || score != 0
        || mode != "all"
        || key != "drone"
        || !monarr_core::valid_nzbget_consumer(title, drone, category)
    {
        return Err(BAD);
    }
    Ok(Command::AppendNzbget {
        bytes: nzb_bytes(data)?,
        category: category.to_owned(),
        priority: prio,
        paused,
        title: title.to_owned(),
        drone: drone.to_owned(),
    })
}

fn rpc_authenticate_headers(headers: &HeaderMap, key: &SecretString) -> Parsed<()> {
    let mut auth = headers.get_all(header::AUTHORIZATION).iter();
    let basic = auth
        .next()
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Basic "))
        .filter(|s| s.len() <= 2048 && auth.next().is_none())
        .ok_or(UNAUTHORIZED)?;
    let decoded = STANDARD.decode(basic).map_err(|_| UNAUTHORIZED)?;
    valid_key(
        std::str::from_utf8(&decoded)
            .ok()
            .and_then(|s| s.strip_prefix("monarr:"))
            .map(str::to_owned),
        key,
    )
}

async fn rpc_parse_op(req: Request, key: &SecretString) -> Parsed<(CompatOp, RpcId)> {
    let verified_handoff = handoff_requested(&req)?;
    rpc_authenticate_headers(req.headers(), key)?;
    if media_type(req.headers())? != "application/json" {
        return Err(StatusCode::UNSUPPORTED_MEDIA_TYPE);
    }
    let body = to_bytes(req.into_body(), MAX_RPC)
        .await
        .map_err(|_| LARGE)?;
    let Rpc {
        method,
        params,
        id,
        versioned,
    } = serde_json::from_slice(&body).map_err(|_| BAD)?;
    if id.get().len() > 96 {
        return Err(BAD);
    }
    let id: Value = serde_json::from_str(id.get()).map_err(|_| BAD)?;
    if !id.is_i64() && !id.is_string() {
        return Err(BAD);
    }
    let op = if method == "append" {
        CompatOp::Queue(rpc_append(params.get(), verified_handoff)?)
    } else {
        if params.get().len() > MAX_FIELDS {
            return Err(LARGE);
        }
        let args: Value = serde_json::from_str(params.get()).map_err(|_| BAD)?;
        match method {
            "version" if args == json!([]) => CompatOp::Queue(Command::Version),
            "config" if args == json!([]) => CompatOp::Queue(Command::Categories),
            "status" if args == json!([]) => CompatOp::NzbStatusEnriched,
            "servervolumes" if args == json!([]) => CompatOp::NzbServerVolumes,
            "pausedownload" if args == json!([]) => CompatOp::NzbGlobalPause,
            "resumedownload" if args == json!([]) => CompatOp::NzbGlobalResume,
            "scheduleresume" => {
                let (seconds,): (u64,) = serde_json::from_value(args).map_err(|_| BAD)?;
                if seconds > MAX_SCHEDULE_SECS {
                    return Err(BAD);
                }
                CompatOp::NzbScheduleResume { seconds }
            }
            "rate" => {
                let (kbps,): (u64,) = serde_json::from_value(args).map_err(|_| BAD)?;
                if kbps > MAX_SPEED_LIMIT_BPS / 1024 {
                    return Err(BAD);
                }
                CompatOp::NzbSetRate { kbps }
            }
            "rss_preview" => {
                let (rules, items): (Vec<RssPreviewRuleInput>, Vec<RssPreviewItemInput>) =
                    serde_json::from_value(args).map_err(|_| BAD)?;
                CompatOp::RssPreview(RssPreviewRequest { rules, items })
            }
            "sorting_preview" => {
                let (req,): (SortingPreviewRequest,) =
                    serde_json::from_value(args).map_err(|_| BAD)?;
                CompatOp::SortingPreview(req)
            }
            "listfiles" => {
                let bounds: Vec<i32> = serde_json::from_value(args).map_err(|_| BAD)?;
                CompatOp::Queue(match bounds.as_slice() {
                    [] | [0, 0] | [0, 0, 0] => Command::Files {
                        group: None,
                        range: None,
                    },
                    &[0, 0, id] if id > 0 => Command::Files {
                        group: Some(id),
                        range: None,
                    },
                    &[first, last] | &[first, last, 0] if first > 0 && first <= last => {
                        Command::Files {
                            group: None,
                            range: Some(first..=last),
                        }
                    }
                    _ => return Err(BAD),
                })
            }
            "monarr.output" => {
                let (id, name, hash): (i32, String, String) =
                    serde_json::from_value(args).map_err(|_| BAD)?;
                CompatOp::Queue(output(id, &name, hash)?)
            }
            "listgroups" if args == json!([0]) || args == json!([]) => {
                CompatOp::NzbListGroupsEnriched(Command::List {
                    history: false,
                    start: 0,
                    limit: MAX_QUEUE_ROWS,
                    filters: Default::default(),
                })
            }
            "history" if args == json!([false]) || args == json!([true]) || args == json!([]) => {
                CompatOp::Queue(Command::List {
                    history: true,
                    start: 0,
                    limit: MAX_QUEUE_ROWS,
                    filters: UsenetQueueFilters {
                        include_hidden: args == json!([true]),
                        ..Default::default()
                    },
                })
            }
            "editqueue" => {
                let (action, text, ids): (String, String, Vec<i32>) =
                    serde_json::from_value(args).map_err(|_| BAD)?;
                if (!text.is_empty()
                    && !matches!(
                        action.as_str(),
                        "FileMoveOffset" | "GroupMoveOffset" | "GroupSetPriority"
                    ))
                    || ids.is_empty()
                    || ids.len() > 256
                    || ids.iter().any(|&id| id <= 0)
                {
                    return Err(BAD);
                }
                CompatOp::Queue(match (action.as_str(), ids.as_slice()) {
                    ("FileMoveTop", _) => file_move(None, ids, UsenetFileMove::Top)?,
                    ("FileMoveBottom", _) => file_move(None, ids, UsenetFileMove::Bottom)?,
                    ("FileMoveOffset", _) => file_move(
                        None,
                        ids,
                        UsenetFileMove::Offset(text.parse().map_err(|_| BAD)?),
                    )?,
                    ("FileReorder", _) => file_move(None, ids, UsenetFileMove::Reorder)?,
                    ("GroupMoveTop" | "GroupMoveBottom" | "GroupMoveOffset", _) => {
                        check_move_ids(&ids)?;
                        let movement = match action.as_str() {
                            "GroupMoveTop" => UsenetFileMove::Top,
                            "GroupMoveBottom" => UsenetFileMove::Bottom,
                            _ => UsenetFileMove::Offset(text.parse().map_err(|_| BAD)?),
                        };
                        Command::MoveGroups { ids, movement }
                    }
                    ("GroupSetPriority", &[id]) => Command::GroupSetPriority {
                        id,
                        priority: text.parse().map_err(|_| BAD)?,
                    },
                    ("GroupPause" | "GroupResume", &[id]) => Command::Toggle {
                        id,
                        paused: action == "GroupPause",
                    },
                    (name, &[id]) if name.starts_with("History") => Command::History {
                        id,
                        action: match name {
                            "HistoryMarkGood" => UsenetHistoryAction::Mark(UsenetHistoryMark::Good),
                            "HistoryMarkBad" => UsenetHistoryAction::Mark(UsenetHistoryMark::Bad),
                            "HistoryMarkSuccess" => {
                                UsenetHistoryAction::Mark(UsenetHistoryMark::Success)
                            }
                            "HistoryReturn" => UsenetHistoryAction::Return,
                            "HistoryProcess" => UsenetHistoryAction::Process,
                            "HistoryRedownload" => UsenetHistoryAction::Redownload,
                            _ => return Err(BAD),
                        },
                    },
                    ("GroupPauseAllPars" | "GroupPauseExtraPars", &[id]) => Command::PausePars {
                        selection: UsenetFileSelection::Group(id),
                        extra_only: action == "GroupPauseExtraPars",
                    },
                    ("FilePause" | "FileResume" | "FilePauseAllPars" | "FilePauseExtraPars", _) => {
                        let count = ids.len();
                        let ids = ids.into_iter().collect::<std::collections::BTreeSet<_>>();
                        if ids.len() != count {
                            return Err(BAD);
                        }
                        if action.ends_with("Pars") {
                            Command::PausePars {
                                selection: UsenetFileSelection::Files(ids),
                                extra_only: action == "FilePauseExtraPars",
                            }
                        } else {
                            Command::ToggleFiles {
                                ids,
                                paused: action == "FilePause",
                            }
                        }
                    }
                    _ => return Err(BAD),
                })
            }
            _ => return Err(BAD),
        }
    };
    Ok((
        op,
        RpcId {
            value: id,
            versioned,
        },
    ))
}

#[cfg(test)]
async fn rpc(req: Request, key: &SecretString) -> Parsed<(Command, RpcId)> {
    let (op, id) = rpc_parse_op(req, key).await?;
    let cmd = match op {
        CompatOp::Queue(cmd) | CompatOp::NzbListGroupsEnriched(cmd) => cmd,
        CompatOp::NzbStatusEnriched => Command::Status,
        _ => return Err(BAD),
    };
    Ok((cmd, id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, extract::ConnectInfo};
    use monarr_core::{
        config::{UsenetCompatConfig, WebConfig},
        ModuleDescriptor, Result,
    };
    use monarr_kernel::ControlPlane;
    use std::{io::Write, net::SocketAddr};
    use tokio::sync::Notify;

    const MARKER: &str = "0123456789abcdef0123456789abcdef";

    #[derive(Default)]
    struct PendingWrite {
        admitted: Notify,
        commit: Notify,
        finished: Notify,
    }

    #[async_trait::async_trait]
    impl ControlPlane for PendingWrite {
        async fn get_redacted_config(&self) -> Result<Value> {
            unreachable!()
        }
        async fn patch_config(&self, _: Value) -> Result<Value> {
            unreachable!()
        }
        async fn status_json(&self) -> Result<Value> {
            unreachable!()
        }
        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            vec![]
        }
        async fn toggle_module(&self, _: ModuleId, _: bool) -> Result<ModuleDescriptor> {
            unreachable!()
        }
        async fn require_module_enabled(&self, id: ModuleId) -> Result<()> {
            assert_eq!(id, ModuleId::Usenet);
            Ok(())
        }
        async fn usenet_queue(
            &self,
            driver: UsenetQueueDriver,
            cmd: Command,
            scope: &UsenetCompatConfig,
        ) -> Result<Value> {
            if let Command::Append {
                bytes,
                category,
                paused,
                marker,
                verified_handoff,
                duplicate,
            } = cmd
            {
                assert!(scope.writable);
                assert_eq!(category, "tv");
                assert!(paused && !verified_handoff);
                assert_eq!(marker.as_deref(), Some(MARKER));
                assert!(duplicate.is_none());
                return Ok(json!({"digest":monarr_core::usenet_job_id("usenet", &bytes)}));
            }
            if let Command::AppendSab {
                bytes,
                category,
                paused,
                priority,
            } = cmd
            {
                assert_eq!(driver, UsenetQueueDriver::Sabnzbd);
                assert!(scope.writable && !paused);
                assert_eq!(priority, 2);
                assert_eq!(category, "tv");
                return Ok(json!({"digest":monarr_core::usenet_job_id("usenet", &bytes)}));
            }
            if let Command::AppendNzbget {
                bytes,
                category,
                priority,
                paused,
                title,
                drone,
            } = cmd
            {
                assert_eq!(driver, UsenetQueueDriver::Nzbget);
                assert!(scope.writable && paused);
                assert_eq!(priority, 0);
                assert_eq!(category, "tv");
                assert_eq!(title, "Noche.S01E01");
                assert_eq!(drone, MARKER);
                return Ok(json!({"digest":monarr_core::usenet_job_id("usenet", &bytes)}));
            }
            if matches!(cmd, Command::Categories) {
                assert_eq!(driver, UsenetQueueDriver::Sabnzbd);
                return Ok(json!({"categories":scope.categories}));
            }
            assert!(matches!(
                cmd,
                Command::Toggle {
                    id: 1,
                    paused: true
                }
            ));
            self.admitted.notify_one();
            self.commit.notified().await;
            self.finished.notify_one();
            Ok(json!({"status":true}))
        }
    }

    fn gzip(bytes: &[u8]) -> Vec<u8> {
        let mut encoder = flate2::GzBuilder::new()
            .filename("private-name.nzb")
            .write(Vec::new(), flate2::Compression::fast());
        encoder.write_all(bytes).unwrap();
        encoder.finish().unwrap()
    }

    fn multipart(data: &[u8], key: &str) -> Request {
        sab_upload(
            data,
            key,
            &format!("monarr_{MARKER}.nzb.gz"),
            &[("priority", "-2")],
        )
    }

    fn sab_upload(data: &[u8], key: &str, filename: &str, extra: &[(&str, &str)]) -> Request {
        let mut fields = Vec::new();
        for (name, value) in [("apikey", key), ("mode", "addfile"), ("cat", "tv")]
            .into_iter()
            .chain(extra.iter().copied())
        {
            write!(
                fields,
                "--test\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
            )
            .unwrap();
        }
        write!(fields, "--test\r\nContent-Disposition: form-data; name=\"name\"; filename=\"{filename}\"\r\n\r\n").unwrap();
        fields.extend_from_slice(data);
        fields.extend_from_slice(b"\r\n--test--\r\n");
        Request::post("/sabnzbd/api")
            .header(header::CONTENT_TYPE, "multipart/form-data; boundary=test")
            .body(Body::from(fields))
            .unwrap()
    }

    fn append(data: &[u8]) -> Request {
        let name = format!("monarr_{MARKER}");
        let args = json!({
            "id": 7, "method":"append",
            "params":[format!("{name}.nzb.gz"), STANDARD.encode(data), "tv", 0, false, true, name, 0, "SCORE", false, []]
        });
        rpc_request(args)
    }

    fn consumer(data: &[u8]) -> Value {
        json!({
            "jsonrpc":"2.0", "id":"01234567", "method":"append",
            "params":["Noche.S01E01.nzb", STANDARD.encode(data), "tv", 0, false, true, "", 0, "all", ["drone", MARKER]]
        })
    }

    fn rpc_request(args: Value) -> Request {
        Request::post("/nzbget/jsonrpc")
            .header(header::CONTENT_TYPE, "application/json")
            .header(
                header::AUTHORIZATION,
                format!("Basic {}", STANDARD.encode("monarr:fixture")),
            )
            .body(Body::from(args.to_string()))
            .unwrap()
    }

    async fn request(req: Request, enabled: bool, writable: bool) -> (StatusCode, Value) {
        request_with(req, enabled, writable, Arc::new(PendingWrite::default())).await
    }

    async fn request_with(
        req: Request,
        enabled: bool,
        writable: bool,
        control: Arc<dyn ControlPlane>,
    ) -> (StatusCode, Value) {
        let cfg = WebConfig {
            usenet_compat: UsenetCompatConfig {
                enabled,
                writable,
                api_key: Some("fixture".into()),
                categories: vec!["tv".into()],
                ..Default::default()
            },
            ..Default::default()
        };
        let state = WebAppState {
            cfg: cfg.clone(),
            control,
            events: Default::default(),
            mcp: None,
        };
        let slots = Slots(Arc::new(Semaphore::new(1)));
        let response = endpoint(
            State(state),
            Extension(EffectiveWebConfig(Arc::new(cfg))),
            Extension(Arc::new(WebReadCache::new())),
            Extension(slots.clone()),
            req,
        )
        .await;
        assert_eq!(slots.0.available_permits(), 1);
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
        (
            status,
            if bytes.is_empty() {
                Value::Null
            } else {
                serde_json::from_slice(&bytes).unwrap()
            },
        )
    }

    fn sab_form(fields: &str) -> Request {
        Request::post("/sabnzbd/api")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(format!("apikey=fixture&{fields}")))
            .unwrap()
    }

    #[tokio::test]
    async fn usenet_compat_sab_sort_rejects_ambiguous_bulk_writes() {
        let key = SecretString::from("fixture");
        let form = |suffix: &str| sab_form(&format!("mode=queue&name=sort{suffix}"));
        assert!(matches!(
            sab(form("&sort=ByTeS&dir=DESC"), &key).await,
            Ok(Command::SabSort {
                field: UsenetSabSort::Size,
                descending: true
            })
        ));
        assert!(matches!(
            sab(form("&sort=avg_age"), &key).await,
            Ok(Command::SabSort {
                field: UsenetSabSort::AverageAge,
                descending: false
            })
        ));
        for suffix in [
            "",
            "&sort=",
            "&sort=unexpected",
            "&sort=name&dir=up",
            "&sort=size&sort=bytes",
            "&sort=remaining&value=SABnzbd_nzo_7",
            "&sort=size&cat=tv",
            "&sort=remaining_bytes&limit=1",
        ] {
            assert!(
                matches!(sab(form(suffix), &key).await, Err(BAD)),
                "{suffix}"
            );
        }
        let (status, reply) = request(form("&sort=name"), true, false).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(reply["status"], false);
    }

    #[tokio::test]
    async fn usenet_compat_sab_switch_and_priority_require_exact_scoped_fields() {
        let key = SecretString::from("fixture");
        let switch =
            |target: &str| sab_form(&format!("mode=switch&value=SABnzbd_nzo_7&value2={target}"));
        let priority = |value: &str| {
            sab_form(&format!(
                "mode=queue&name=priority&value=SABnzbd_nzo_7&value2={value}"
            ))
        };
        for index in [0, MAX_QUEUE_ROWS - 1] {
            assert!(matches!(sab(switch(&index.to_string()), &key).await,
                Ok(Command::SabSwitch { id: 7, destination: UsenetSabDestination::Index(n) }) if n == index));
        }
        assert!(matches!(
            sab(switch("SABnzbd_nzo_13"), &key).await,
            Ok(Command::SabSwitch {
                id: 7,
                destination: UsenetSabDestination::Id(13)
            })
        ));
        for n in -1..=2 {
            assert!(matches!(sab(priority(&n.to_string()), &key).await,
                Ok(Command::SabPriority { id: 7, priority }) if priority == n));
        }
        for bad in [
            "",
            "-1",
            "%2B1",
            "1%20",
            "1.0",
            "10000",
            "999999999999999999999",
            "SABnzbd_nzf_1",
            "SABnzbd_nzo_0",
            "SABnzbd_nzo_01",
            "0&value2=1",
            "0&cat=tv",
        ] {
            assert!(matches!(sab(switch(bad), &key).await, Err(BAD)), "{bad}");
        }
        for bad in ["", "-2", "3", "%2B1", "1.0", "1&name=priority", "1&cat=tv"] {
            assert!(matches!(sab(priority(bad), &key).await, Err(BAD)), "{bad}");
        }
        for fields in [
            "mode=switch&value=7&value2=1",
            "mode=switch&value=SABnzbd_nzo_7",
            "mode=queue&name=priority&value=SABnzbd_nzo_1,SABnzbd_nzo_2&value2=0",
        ] {
            assert!(
                matches!(sab(sab_form(fields), &key).await, Err(BAD)),
                "{fields}"
            );
        }
        for req in [switch("0"), priority("1")] {
            let (status, body) = request(req, true, false).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(body["status"], false);
        }
    }

    #[tokio::test]
    async fn usenet_compat_sab_upload_priority_preserves_peer_identity() {
        let key = SecretString::from("fixture");
        let upload =
            |filename: &str, extra: &[(&str, &str)]| sab_upload(b"abc", "fixture", filename, extra);
        for (input, held, rank) in [
            (None, false, 0),
            (Some("-2"), true, 0),
            (Some("-1"), false, -1),
            (Some("0"), false, 0),
            (Some("1"), false, 1),
            (Some("2"), false, 2),
        ] {
            let fields = input.map(|v| ("priority", v));
            let req = upload("ordinary.nzb", fields.as_slice());
            assert!(matches!(sab(req, &key).await,
                Ok(Command::AppendSab { bytes, category, paused, priority })
                    if bytes == b"abc" && category == "tv" && paused == held && priority == rank));
        }
        let peer = format!("monarr_{MARKER}.nzb");
        let name = format!("monarr_{MARKER}");
        let mut verified = upload(&peer, &[("nzbname", &name), ("priority", "-2")]);
        verified
            .headers_mut()
            .insert(monarr_core::USENET_HANDOFF_HEADER, "1".parse().unwrap());
        assert!(matches!(sab(verified, &key).await, Ok(Command::Append {
            marker: Some(s), paused: true, verified_handoff: true, duplicate: None, ..
        }) if s == MARKER));
        for invalid in ["-3", "3", "0.5", ""] {
            let req = upload("ordinary.nzb", &[("priority", invalid)]);
            assert!(matches!(sab(req, &key).await, Err(BAD)), "{invalid}");
        }
        let mut handoff = upload("ordinary.nzb", &[("priority", "1")]);
        handoff
            .headers_mut()
            .insert(monarr_core::USENET_HANDOFF_HEADER, "1".parse().unwrap());
        for bad in [
            handoff,
            upload(&peer, &[("priority", "-1")]),
            upload(&peer, &[("nzbname", "ordinary"), ("priority", "2")]),
            upload("ordinary.nzb", &[("nzbname", &name), ("priority", "1")]),
        ] {
            assert!(matches!(sab(bad, &key).await, Err(BAD)));
        }
    }

    #[tokio::test]
    async fn usenet_compat_sab_filters_are_bounded_and_unambiguous() {
        async fn parse(fields: &str) -> Parsed<Command> {
            sab(sab_form(fields), &SecretString::from("fixture")).await
        }

        let queue = parse("mode=queue&cat=tv%2C%2A&nzo_ids=SABnzbd_nzo_1%2CSABnzbd_nzo_2&status=Queued%2CPaused&start=2&limit=3").await.unwrap();
        assert!(!queue.mutates());
        let Command::List {
            history: false,
            start: 2,
            limit: 3,
            filters,
        } = queue
        else {
            panic!("expected a paged queue")
        };
        assert_eq!(filters.categories, [String::new(), "tv".to_owned()].into());
        assert_eq!(filters.ids, [1, 2].into());
        for fields in [
            "mode=queue&cat=tv&start=0&limit=0",
            "mode=queue&cat=tv&start=3&limit=0",
            "mode=queue&cat=tv&start=3",
        ] {
            let Command::List {
                history: false,
                start: 0,
                limit: 10_000,
                filters,
            } = parse(fields).await.unwrap()
            else {
                panic!("expected bounded full queue for {fields}")
            };
            assert_eq!(filters.categories, ["tv".to_owned()].into());
        }
        assert_eq!(
            filters.statuses,
            ["Paused".to_owned(), "Queued".to_owned()].into()
        );
        let history = parse("mode=history&category=movies&failed_only=1")
            .await
            .unwrap();
        let Command::List {
            history: true,
            filters,
            ..
        } = history
        else {
            panic!("expected filtered history")
        };
        assert_eq!(filters.categories, ["movies".to_owned()].into());
        assert_eq!(filters.statuses, ["Failed".to_owned()].into());
        for bad in [
            "mode=queue&category=movies&cat=tv",
            "mode=queue&limit=10001",
            "mode=queue&start=10001&limit=0",
            "mode=queue&limit=0&limit=1",
            "mode=history&limit=0",
            "mode=queue&cat=",
            "mode=queue&nzo_ids=SABnzbd_nzo_01",
            "mode=queue&nzo_ids=SABnzbd_nzo_1%2C",
            "mode=history&status=Completed&failed_only=1",
            "mode=queue&failed_only=1",
            "mode=queue&name=pause&value=SABnzbd_nzo_1&cat=tv",
            &format!("mode=queue&cat={}tv", "tv,".repeat(256)),
        ] {
            assert!(matches!(parse(bad).await, Err(BAD)), "{bad}");
        }
    }

    #[tokio::test]
    async fn usenet_compat_sab_multipart_moves_use_a_text_action_and_bounded_ids() {
        async fn parse(count: usize, filename: &str) -> Parsed<Command> {
            let ids = (1..=count)
                .map(|i| format!("SABnzbd_nzf_{i}"))
                .collect::<Vec<_>>()
                .join(",");
            let body = format!(concat!(
                "--test\r\nContent-Disposition: form-data; name=\"apikey\"\r\n\r\nfixture\r\n",
                "--test\r\nContent-Disposition: form-data; name=\"name\"{}\r\n\r\ntop\r\n",
                "--test\r\nContent-Disposition: form-data; name=\"value\"\r\n\r\nSABnzbd_nzo_1\r\n",
                "--test\r\nContent-Disposition: form-data; name=\"nzf_ids\"\r\n\r\n{}\r\n",
                "--test\r\nContent-Disposition: form-data; name=\"mode\"\r\n\r\nmove_nzf_bulk\r\n--test--\r\n"
            ), filename, ids);
            let request = Request::post("/sabnzbd/api")
                .header(header::CONTENT_TYPE, "multipart/form-data; boundary=test")
                .body(Body::from(body))
                .unwrap();
            sab(request, &SecretString::from("fixture")).await
        }
        assert!(matches!(parse(256, "").await, Ok(Command::MoveFiles {
            group: Some(1), movement: UsenetFileMove::Top, ids
        }) if ids == (1..=256).collect::<Vec<_>>()));
        assert!(matches!(parse(257, "").await, Err(BAD)));
        assert!(matches!(parse(1, "; filename=\"job.nzb\"").await, Err(BAD)));
    }

    #[test]
    fn usenet_compat_nzbget_duplicate_policy_preserves_key_score_and_name_fallback() {
        for (mode, expected, score) in [
            ("SCORE", UsenetDuplicateMode::Score, -42),
            ("ALL", UsenetDuplicateMode::All, 0),
            ("FORCE", UsenetDuplicateMode::Force, i32::MAX),
        ] {
            for key in ["", "series=123-S01E01"] {
                let args = json!([
                    "Série.nzb.nzb.gz",
                    "YQ==",
                    "tv",
                    0,
                    false,
                    true,
                    key,
                    score,
                    mode,
                    false,
                    []
                ]);
                let Command::Append {
                    marker: None,
                    verified_handoff: false,
                    duplicate: Some(policy),
                    paused: true,
                    ..
                } = rpc_append(&args.to_string(), false).unwrap()
                else {
                    panic!("expected a named NZBGet upload");
                };
                assert_eq!(policy.name, "Série.nzb");
                assert_eq!(policy.key, key);
                assert_eq!(policy.score, score);
                assert_eq!(policy.mode, expected);
                assert!(policy.initial_priority.is_none());
                let mut high = args.clone();
                high[3] = json!(43);
                high[4] = json!(true);
                assert!(matches!(rpc_append(&high.to_string(), false),
                    Ok(Command::Append { duplicate: Some(p), .. }) if p.initial_top && p.initial_priority.map(|v|v.get()) == Some(43)));
                assert_eq!(json!(policy.mode), mode);
            }
        }
        let empty = r#"["","YQ==","tv",0,false,false,"",0,"SCORE",false,[]]"#;
        assert!(matches!(
            rpc_append(empty, false),
            Ok(Command::Append {
                marker: None,
                duplicate: None,
                ..
            })
        ));
    }

    #[test]
    fn usenet_compat_nzbget_duplicate_policy_rejects_invalid_metadata_and_peer_impersonation() {
        let ordinary = json!([
            "show.nzb",
            "YQ==",
            "tv",
            0,
            false,
            false,
            "",
            0,
            "SCORE",
            false,
            []
        ]);
        assert!(matches!(rpc_append(&ordinary.to_string(), true), Err(BAD)));
        let token = format!("monarr_{MARKER}");
        for (index, invalid) in [
            (0, json!("../show.nzb")),
            (0, json!("show\n.nzb")),
            (0, json!("x".repeat(241))),
            (0, json!("monarr_invalid.nzb")),
            (0, json!(token.to_uppercase())),
            (6, json!(token)),
            (6, json!("MONARR_opaque")),
            (6, json!("../file")),
            (6, json!("key\tvalue")),
            (6, json!("x".repeat(257))),
            (7, json!(i64::from(i32::MAX) + 1)),
            (8, json!("all")),
            (8, json!({"FORCE": null})),
            (9, json!(true)),
            (10, json!(["drone", MARKER])),
        ] {
            let mut args = ordinary.clone();
            args[index] = invalid;
            assert!(
                matches!(rpc_append(&args.to_string(), false), Err(BAD)),
                "field {index}"
            );
        }
        let mut peer = ordinary;
        peer[0] = json!(format!("{token}.nzb"));
        peer[6] = json!(token);
        for handoff in [false, true] {
            assert!(
                matches!(rpc_append(&peer.to_string(), handoff), Ok(Command::Append {
                marker: Some(marker), verified_handoff, duplicate: None, ..
            }) if marker == MARKER && verified_handoff == handoff)
            );
            for (index, invalid) in [
                (3, json!(50)),
                (4, json!(true)),
                (6, json!("series=123")),
                (6, json!(format!("monarr_{}", "f".repeat(32)))),
                (7, json!(1)),
                (8, json!("ALL")),
                (8, json!("FORCE")),
            ] {
                let mut args = peer.clone();
                args[index] = invalid;
                assert!(matches!(rpc_append(&args.to_string(), handoff), Err(BAD)));
            }
        }
    }

    #[tokio::test]
    async fn usenet_group_order_requires_bounded_unique_ids_and_write_access() {
        let req = |action: &str, offset: &str, ids: Vec<i32>| {
            rpc_request(json!({
                "id":"group","method":"editqueue","params":[action,offset,ids]
            }))
        };
        let key: SecretString = "fixture".into();
        for (action, offset, expected) in [
            ("GroupMoveTop", "", UsenetFileMove::Top),
            ("GroupMoveBottom", "", UsenetFileMove::Bottom),
            ("GroupMoveOffset", "+4", UsenetFileMove::Offset(4)),
            ("GroupMoveOffset", "-2", UsenetFileMove::Offset(-2)),
        ] {
            let (cmd, _) = rpc(req(action, offset, vec![7, 1]), &key).await.unwrap();
            assert!(cmd.mutates());
            assert!(matches!(cmd, Command::MoveGroups { ids, movement }
                if ids == [7,1] && movement == expected));
            let (code, reply) = request(req(action, offset, vec![7]), true, false).await;
            assert_eq!(code, StatusCode::OK);
            assert_eq!(reply, json!({"id":"group","result":false}));
        }
        for (action, offset, ids) in [
            ("GroupMoveTop", "", vec![]),
            ("GroupMoveTop", "", vec![1, 1]),
            ("GroupMoveBottom", "", vec![1, 0]),
            ("GroupMoveTop", "1", vec![2]),
            ("GroupMoveOffset", "2x", vec![1]),
            ("GroupMoveOffset", "", vec![1]),
            ("GroupMoveBottom", "", (1..=257).collect()),
            ("GroupReorder", "", vec![1, 2]),
        ] {
            assert!(matches!(
                rpc(req(action, offset, ids), &key).await,
                Err(BAD)
            ));
        }
    }

    #[tokio::test]
    async fn usenet_group_priority_accepts_one_signed_rank_and_requires_write_access() {
        let req = |rank: Value, ids: Value| {
            rpc_request(json!({
                "id":"p","method":"editqueue","params":["GroupSetPriority", rank, ids]
            }))
        };
        let key: SecretString = "fixture".into();
        for (text, value) in [("-999", -999), ("0", 0), ("+27", 27), ("101", 101)] {
            let (cmd, _) = rpc(req(json!(text), json!([7])), &key).await.unwrap();
            assert!(cmd.mutates());
            assert!(matches!(cmd, Command::GroupSetPriority {id:7, priority} if priority == value));
        }
        for bad in [
            json!(50),
            json!(""),
            json!("27tail"),
            json!("1.5"),
            json!("2147483648"),
        ] {
            assert!(matches!(rpc(req(bad, json!([7])), &key).await, Err(BAD)));
        }
        assert!(matches!(
            rpc(req(json!("1"), json!([7, 8])), &key).await,
            Err(BAD)
        ));
        let (code, reply) = request(req(json!("1"), json!([7])), true, false).await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(reply, json!({"id":"p","result":false}));
    }

    #[tokio::test]
    async fn usenet_compat_history_edits_are_scoped_writes_with_exact_arguments() {
        let rpc_body = |params| json!({"id":"hist","method":"editqueue","params":params});
        let key: SecretString = "fixture".into();
        for (params, include) in [
            (json!([]), false),
            (json!([false]), false),
            (json!([true]), true),
        ] {
            let body = json!({"id":"hist","method":"history","params":params});
            let (cmd, _) = rpc(rpc_request(body), &key).await.unwrap();
            assert!(!cmd.mutates());
            assert!(
                matches!(cmd, Command::List { history: true, filters, .. } if filters.include_hidden == include)
            );
        }
        for (name, expected) in [
            (
                "HistoryMarkGood",
                UsenetHistoryAction::Mark(UsenetHistoryMark::Good),
            ),
            (
                "HistoryMarkBad",
                UsenetHistoryAction::Mark(UsenetHistoryMark::Bad),
            ),
            (
                "HistoryMarkSuccess",
                UsenetHistoryAction::Mark(UsenetHistoryMark::Success),
            ),
            ("HistoryReturn", UsenetHistoryAction::Return),
            ("HistoryProcess", UsenetHistoryAction::Process),
            ("HistoryRedownload", UsenetHistoryAction::Redownload),
        ] {
            let body = rpc_body(json!([name, "", [23]]));
            let (cmd, _) = rpc(rpc_request(body.clone()), &key).await.unwrap();
            assert!(cmd.mutates());
            assert!(matches!(cmd, Command::History {id:23,action} if action==expected));
            let (code, reply) = request(rpc_request(body), true, false).await;
            assert_eq!(code, StatusCode::OK);
            assert_eq!(reply, json!({"id":"hist","result":false}));
        }
        for args in [
            json!(["HistoryMarkNone", "", [23]]),
            json!(["HistoryReturn", "", [23, 24]]),
            json!(["HistoryRedownload", "force", [23]]),
            json!(["HistoryProcess", "", [-1]]),
        ] {
            assert!(matches!(
                rpc(rpc_request(rpc_body(args)), &key).await,
                Err(BAD)
            ));
        }
    }

    #[tokio::test]
    async fn usenet_compat_nzbget_consumer_append_requires_exact_parameters() {
        let key = SecretString::from("fixture");
        let args = consumer(b"<nzb/>");
        let mut unpaused = args.clone();
        unpaused["params"][0] = json!("Série.nzb.nzb");
        unpaused["params"][5] = json!(false);
        assert!(matches!(rpc(rpc_request(unpaused), &key).await,
            Ok((Command::AppendNzbget { paused: false, title, .. }, _)) if title == "Série.nzb"));

        for prio in [-100, -50, 0, 50, 100] {
            let mut request = args.clone();
            request["params"][3] = json!(prio);
            assert!(matches!(rpc(rpc_request(request), &key).await,
                Ok((Command::AppendNzbget { priority, paused: true, .. }, _)) if priority == prio));
        }
        // Only ordinary named uploads can set a rank on the eleven-argument form.
        // Peer tokens and unnamed uploads still require priority zero.
        for name in [format!("monarr_{MARKER}.nzb"), String::new()] {
            let args = json!([
                name,
                "YQ==",
                "tv",
                50,
                false,
                true,
                "",
                0,
                "SCORE",
                false,
                []
            ]);
            assert!(matches!(rpc_append(&args.to_string(), false), Err(BAD)));
        }

        for (index, invalid) in [
            (0, json!("../bad.nzb")),
            (0, json!("NoExtension")),
            (0, json!("Extension.NZB")),
            (1, json!("https://example.invalid/")),
            (2, json!("")),
            (3, json!(-101)),
            (3, json!(101)),
            (3, json!(900)),
            (3, json!("50")),
            (3, json!(1.5)),
            (4, json!(true)),
            (5, json!(0)),
            (6, json!("key")),
            (7, json!(1)),
            (8, json!("SCORE")),
            (9, json!(["other", MARKER])),
            (9, json!(["drone", MARKER.to_uppercase()])),
            (9, json!(["drone", MARKER, "extra"])),
            (9, json!([["drone", MARKER]])),
        ] {
            let mut bad = args.clone();
            bad["params"][index] = invalid;
            assert!(
                matches!(rpc(rpc_request(bad), &key).await, Err(BAD)),
                "field {index}"
            );
        }
        let mut extra = args.clone();
        extra["params"].as_array_mut().unwrap().push(json!([]));
        assert!(matches!(rpc(rpc_request(extra), &key).await, Err(BAD)));
        let mut peer = rpc_request(args);
        peer.headers_mut()
            .insert(monarr_core::USENET_HANDOFF_HEADER, "1".parse().unwrap());
        assert!(matches!(rpc(peer, &key).await, Err(BAD)));
    }

    #[tokio::test]
    async fn usenet_compat_gzip_uploads_share_native_identity_and_policy() {
        let raw = b"<nzb>private</nzb>\r\n";
        let packed = gzip(raw);
        let digest = monarr_core::usenet_job_id("usenet", raw);
        for req in [
            multipart(&packed, "fixture"),
            sab_upload(&packed, "fixture", "ordinary.nzb.gz", &[("priority", "2")]),
            append(&packed),
            append(raw),
            rpc_request(consumer(&packed)),
        ] {
            let (status, json) = request(req, true, true).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(json["digest"], digest);
            assert!(!json.to_string().contains("private"));
        }
        // Even malformed compressed bytes cannot force work before auth
        // or change the usual read-only negative acknowledgement.
        assert_eq!(
            request(append(GZIP), false, true).await.0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            request(multipart(GZIP, "wrong"), true, true).await.0,
            UNAUTHORIZED
        );
        assert_eq!(
            request(append(GZIP), true, false).await.1,
            json!({"id":7,"result":0})
        );
        assert_eq!(
            request(multipart(GZIP, "fixture"), true, false).await.1["status"],
            false
        );
        let mut unauthenticated = rpc_request(consumer(GZIP));
        unauthenticated.headers_mut().remove(header::AUTHORIZATION);
        assert_eq!(request(unauthenticated, true, true).await.0, UNAUTHORIZED);
        assert_eq!(
            request(rpc_request(consumer(GZIP)), true, false).await.1,
            json!({"id":"01234567", "version":"1.1", "result":0})
        );
        assert_eq!(
            request(rpc_request(consumer(GZIP)), true, true).await.0,
            BAD
        );
        assert_eq!(request(append(GZIP), true, true).await.0, BAD);
        let categories = Request::post("/sabnzbd/api")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from("apikey=fixture&mode=get_cats"))
            .unwrap();
        assert_eq!(
            request(categories, true, false).await.1,
            json!({"categories":["tv"]})
        );
    }

    #[test]
    fn usenet_compat_gzip_requires_one_complete_bounded_member() {
        let gz = gzip(b"<nzb/>");
        let mut corrupt = gz.clone();
        let trailer = corrupt.len() - 8;
        corrupt[trailer] ^= 1;
        for invalid in [
            corrupt,
            gzip(b""),
            gzip(&gz),
            gz[..gz.len() - 1].to_vec(),
            [gz.as_slice(), &gz].concat(),
            [gz.as_slice(), &[0]].concat(),
        ] {
            assert_eq!(gunzip(&invalid), Err(BAD));
        }
        let bytes = vec![b'x'; MAX_UPLOAD + 1];
        assert_eq!(
            gunzip(&gzip(&bytes[..MAX_UPLOAD])).unwrap().len(),
            MAX_UPLOAD
        );
        assert_eq!(gunzip(&gzip(&bytes)), Err(LARGE));
    }

    #[tokio::test]
    async fn usenet_compat_disconnected_caller_does_not_cancel_or_unbound_write() {
        let control = Arc::new(PendingWrite::default());
        let cfg = WebConfig {
            usenet_compat: UsenetCompatConfig {
                enabled: true,
                writable: true,
                api_key: Some("fixture".into()),
                categories: vec!["tv".into()],
                ..Default::default()
            },
            ..Default::default()
        };
        let slots = Slots(Arc::new(Semaphore::new(1)));
        let req = Request::post("/sabnzbd/api")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(axum::body::Body::from(
                "apikey=fixture&mode=queue&name=pause&value=SABnzbd_nzo_1",
            ))
            .unwrap();
        let state = WebAppState {
            cfg: cfg.clone(),
            control: control.clone(),
            events: Default::default(),
            mcp: None,
        };
        let handler = tokio::spawn(endpoint(
            State(state),
            Extension(EffectiveWebConfig(Arc::new(cfg))),
            Extension(Arc::new(WebReadCache::new())),
            Extension(slots.clone()),
            req,
        ));
        tokio::time::timeout(Duration::from_secs(2), async {
            control.admitted.notified().await;
            handler.abort();
            assert!(handler.await.unwrap_err().is_cancelled());
            assert_eq!(slots.0.available_permits(), 0);
            control.commit.notify_one();
            control.finished.notified().await;
            let _permit = slots.0.acquire().await.unwrap();
        })
        .await
        .unwrap();
    }

    struct UninvokedControlPlane;

    #[async_trait::async_trait]
    impl ControlPlane for UninvokedControlPlane {
        async fn get_redacted_config(&self) -> Result<Value> {
            unreachable!("ControlPlane must not be invoked")
        }
        async fn patch_config(&self, _: Value) -> Result<Value> {
            unreachable!("ControlPlane must not be invoked")
        }
        async fn status_json(&self) -> Result<Value> {
            unreachable!("ControlPlane must not be invoked")
        }
        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            unreachable!("ControlPlane must not be invoked")
        }
        async fn toggle_module(&self, _: ModuleId, _: bool) -> Result<ModuleDescriptor> {
            unreachable!("ControlPlane must not be invoked")
        }
        async fn require_module_enabled(&self, _: ModuleId) -> Result<()> {
            unreachable!("ControlPlane must not be invoked")
        }
        async fn usenet_queue(
            &self,
            _: UsenetQueueDriver,
            _: Command,
            _: &UsenetCompatConfig,
        ) -> Result<Value> {
            unreachable!("ControlPlane must not be invoked")
        }
    }

    #[tokio::test]
    async fn usenet_compat_intake_rejects_postproc_scripts_and_pp_parameters_before_control_plane()
    {
        let rejected = |req: Request| async {
            let (status, _) = request_with(req, true, true, Arc::new(UninvokedControlPlane)).await;
            assert_eq!(status, BAD);
        };

        for extra in [
            &[("script", "postproc.py")][..],
            &[("script", "None")][..],
            &[("script", "")][..],
            &[("pp", "3")][..],
            &[("priority", "1"), ("script", "postproc.py")][..],
        ] {
            rejected(sab_upload(b"<nzb/>", "fixture", "ordinary.nzb", extra)).await;
        }
        rejected(sab_form("mode=addfile&cat=tv&script=postproc.py")).await;
        for query in [
            "mode=addurl&name=https%3A%2F%2Fexample.invalid%2Fa.nzb&cat=tv&priority=1",
            "mode=addurl&name=https%3A%2F%2Fexample.invalid%2Fa.nzb&cat=tv&script=postproc.py",
        ] {
            rejected(sab_form(query)).await;
        }

        for pp in [
            json!([["*unpack:", "yes"]]),
            json!([{"Name": "Extension.py", "Value": "yes"}]),
            json!([["postproc.py", "1"]]),
            json!([null]),
            json!(["script"]),
        ] {
            let req = rpc_request(json!({
                "id": 9,
                "method": "append",
                "params": [
                    "ordinary.nzb",
                    STANDARD.encode(b"<nzb/>"),
                    "tv",
                    0,
                    false,
                    true,
                    "",
                    0,
                    "SCORE",
                    false,
                    pp
                ]
            }));
            rejected(req).await;
        }

        for pair in [json!(["*unpack:", "yes"]), json!(["postproc.py", "1"])] {
            let mut args = consumer(b"<nzb/>");
            args["params"][9] = pair;
            rejected(rpc_request(args)).await;
        }

        for ok in [
            sab_upload(b"<nzb/>", "fixture", "ordinary.nzb", &[("priority", "2")]),
            append(b"<nzb/>"),
            rpc_request(consumer(b"<nzb/>")),
        ] {
            let (status, _) = request(ok, true, true).await;
            assert_eq!(status, StatusCode::OK);
        }
    }

    struct CompatReadControl;

    #[async_trait::async_trait]
    impl ControlPlane for CompatReadControl {
        async fn get_redacted_config(&self) -> Result<Value> {
            unreachable!()
        }
        async fn patch_config(&self, _: Value) -> Result<Value> {
            unreachable!()
        }
        async fn status_json(&self) -> Result<Value> {
            unreachable!()
        }
        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            vec![]
        }
        async fn toggle_module(&self, _: ModuleId, _: bool) -> Result<ModuleDescriptor> {
            unreachable!()
        }
        async fn require_module_enabled(&self, id: ModuleId) -> Result<()> {
            assert_eq!(id, ModuleId::Usenet);
            Ok(())
        }
        async fn usenet_queue(
            &self,
            driver: UsenetQueueDriver,
            cmd: Command,
            scope: &UsenetCompatConfig,
        ) -> Result<Value> {
            assert_eq!(driver, UsenetQueueDriver::Sabnzbd);
            match cmd {
                Command::Version => Ok(json!({"version": "monarr-test"})),
                Command::Categories => Ok(json!({"categories": scope.categories})),
                _ => unreachable!("unexpected command in CompatReadControl"),
            }
        }
    }

    fn compat_cfg(enabled: bool, writable: bool, categories: Vec<&str>) -> WebConfig {
        WebConfig {
            usenet_compat: UsenetCompatConfig {
                enabled,
                writable,
                api_key: Some("fixture".into()),
                categories: categories.into_iter().map(str::to_owned).collect(),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn loopback_peer(req: &mut Request) {
        req.extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 45678))));
    }

    async fn run_endpoint(
        req: Request,
        cfg: WebConfig,
        control: Arc<dyn ControlPlane>,
    ) -> (StatusCode, HeaderMap, Value) {
        let state = WebAppState {
            cfg: cfg.clone(),
            control,
            events: Default::default(),
            mcp: None,
        };
        let slots = Slots(Arc::new(Semaphore::new(1)));
        let response = endpoint(
            State(state),
            Extension(EffectiveWebConfig(Arc::new(cfg))),
            Extension(Arc::new(WebReadCache::new())),
            Extension(slots.clone()),
            req,
        )
        .await;
        assert_eq!(slots.0.available_permits(), 1);
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
        let body = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap()
        };
        (status, headers, body)
    }

    fn assert_security_headers(headers: &HeaderMap) {
        assert_eq!(
            headers
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
        assert_eq!(
            headers
                .get(header::REFERRER_POLICY)
                .and_then(|v| v.to_str().ok()),
            Some("no-referrer")
        );
    }

    fn loopback_multipart(uri: &str, body_fields: &[(&str, &str)]) -> Request {
        let mut body = Vec::new();
        for (name, val) in body_fields {
            write!(
                body,
                "--test\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{val}\r\n"
            )
            .unwrap();
        }
        write!(
            body,
            "--test\r\nContent-Disposition: form-data; name=\"name\"; filename=\"ordinary.nzb\"\r\n\r\n<nzb/>\r\n--test--\r\n"
        )
        .unwrap();
        let mut req = Request::post(uri)
            .header(header::CONTENT_TYPE, "multipart/form-data; boundary=test")
            .body(Body::from(body))
            .unwrap();
        loopback_peer(&mut req);
        req
    }

    #[tokio::test]
    async fn usenet_compat_rejects_get_head_and_url_query_even_from_loopback() {
        let cfg = compat_cfg(true, true, vec!["tv"]);

        for method in [Method::GET, Method::HEAD] {
            for uri in [
                "/sabnzbd/api?apikey=fixture&mode=version&output=json",
                "/sabnzbd/api?apikey=fixture&mode=get_config&output=json",
                "/sabnzbd/api?apikey=fixture&mode=queue&output=json",
                "/nzbget/jsonrpc",
            ] {
                let mut req = Request::builder()
                    .method(method.clone())
                    .uri(uri)
                    .body(Body::empty())
                    .unwrap();
                loopback_peer(&mut req);
                let (status, headers, _) =
                    run_endpoint(req, cfg.clone(), Arc::new(UninvokedControlPlane)).await;
                assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED, "{method} {uri}");
                assert_security_headers(&headers);
            }
        }

        let mut form_query = Request::post("/sabnzbd/api?apikey=fixture&mode=version&output=json")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from("apikey=fixture&mode=version&output=json"))
            .unwrap();
        loopback_peer(&mut form_query);

        let mut empty_post_query =
            Request::post("/sabnzbd/api?apikey=fixture&mode=get_config&output=json")
                .body(Body::empty())
                .unwrap();
        loopback_peer(&mut empty_post_query);

        let mut rpc_query = Request::post("/nzbget/jsonrpc?apikey=fixture")
            .header(header::CONTENT_TYPE, "application/json")
            .header(
                header::AUTHORIZATION,
                format!("Basic {}", STANDARD.encode("monarr:fixture")),
            )
            .body(Body::from(
                json!({"id": 1, "method": "version", "params": []}).to_string(),
            ))
            .unwrap();
        loopback_peer(&mut rpc_query);

        let multipart_query = loopback_multipart(
            "/sabnzbd/api?apikey=fixture&mode=addfile&output=json&cat=tv&priority=2",
            &[],
        );
        let multipart_both = loopback_multipart(
            "/sabnzbd/api?apikey=fixture&mode=addfile&output=json",
            &[("apikey", "fixture"), ("mode", "addfile"), ("cat", "tv")],
        );
        let mut multipart_handoff = loopback_multipart(
            "/sabnzbd/api?apikey=fixture&mode=addfile",
            &[("apikey", "fixture"), ("mode", "addfile"), ("cat", "tv")],
        );
        multipart_handoff
            .headers_mut()
            .insert(monarr_core::USENET_HANDOFF_HEADER, "1".parse().unwrap());

        for req in [
            form_query,
            empty_post_query,
            rpc_query,
            multipart_query,
            multipart_both,
            multipart_handoff,
        ] {
            let (status, headers, body) =
                run_endpoint(req, cfg.clone(), Arc::new(UninvokedControlPlane)).await;
            assert_eq!(status, BAD);
            assert_security_headers(&headers);
            let serialized = body.to_string();
            assert!(!serialized.contains("apikey"));
            assert!(!serialized.contains("fixture"));
        }
    }

    #[tokio::test]
    async fn usenet_compat_post_form_get_config_projects_scoped_categories_without_secrets() {
        let ro_cfg = compat_cfg(true, false, vec!["tv", "movies"]);
        let rw_cfg = compat_cfg(true, true, vec!["tv", "movies"]);
        let disabled_cfg = compat_cfg(false, false, vec!["tv", "movies"]);

        for cfg in [ro_cfg.clone(), rw_cfg] {
            let mut req = sab_form("mode=get_config&output=json");
            loopback_peer(&mut req);
            let (status, headers, body) = run_endpoint(req, cfg, Arc::new(CompatReadControl)).await;
            assert_eq!(status, StatusCode::OK);
            assert_security_headers(&headers);
            assert_eq!(
                body,
                json!({
                    "config": {
                        "misc": {},
                        "categories": [{"name": "tv"}, {"name": "movies"}]
                    }
                })
            );
            let serialized = body.to_string();
            assert!(!serialized.contains("fixture"));
            assert!(!serialized.contains("apikey"));
        }

        let (status, headers, body) = run_endpoint(
            sab_form("mode=get_cats&output=json"),
            ro_cfg.clone(),
            Arc::new(CompatReadControl),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_security_headers(&headers);
        assert_eq!(body, json!({"categories": ["tv", "movies"]}));

        let bad_key = Request::post("/sabnzbd/api")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from("apikey=wrong&mode=get_config&output=json"))
            .unwrap();
        let (status, headers, body) =
            run_endpoint(bad_key, ro_cfg.clone(), Arc::new(UninvokedControlPlane)).await;
        assert_eq!(status, UNAUTHORIZED);
        assert_security_headers(&headers);
        assert!(!body.to_string().contains("fixture"));

        for fields in [
            "mode=get_config&output=xml",
            "mode=get_config&cat=tv",
            "mode=get_config&script=postproc.py",
        ] {
            let (status, headers, _) = run_endpoint(
                sab_form(fields),
                ro_cfg.clone(),
                Arc::new(UninvokedControlPlane),
            )
            .await;
            assert_eq!(status, BAD, "{fields}");
            assert_security_headers(&headers);
        }

        let (status, headers, _) = run_endpoint(
            sab_form("mode=get_config&output=json"),
            disabled_cfg,
            Arc::new(UninvokedControlPlane),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_security_headers(&headers);
    }

    struct ParityState {
        pause_until: Option<String>,
        speed_limit_bps: Option<u64>,
        patches: Vec<Value>,
        auth_rejected_server: bool,
    }

    struct ParityUsenetControl {
        state: tokio::sync::Mutex<ParityState>,
    }

    impl ParityUsenetControl {
        fn new(auth_rejected_server: bool) -> Self {
            Self {
                state: tokio::sync::Mutex::new(ParityState {
                    pause_until: None,
                    speed_limit_bps: Some(2_097_152),
                    patches: Vec::new(),
                    auth_rejected_server,
                }),
            }
        }
    }

    #[async_trait::async_trait]
    impl ControlPlane for ParityUsenetControl {
        async fn get_redacted_config(&self) -> Result<Value> {
            let st = self.state.lock().await;
            Ok(json!({
                "usenet": {
                    "pause_until": st.pause_until,
                    "speed_limit_bytes_per_second": st.speed_limit_bps,
                    "daily_quota_bytes": 1_000_000u64,
                    "servers": [
                        {
                            "name": "primary",
                            "priority": 0,
                            "username": "secret_nntp_user",
                            "password": "TOP_SECRET_NNTP_PW"
                        },
                        {
                            "name": "backup",
                            "priority": 10,
                            "username": "secret_nntp_user",
                            "password": "TOP_SECRET_NNTP_PW"
                        }
                    ]
                },
                "storage": {
                    "media_roots": [std::env::temp_dir().canonicalize().unwrap_or_else(|_| std::env::temp_dir()).to_string_lossy().into_owned()],
                    "download_roots": []
                }
            }))
        }

        async fn patch_config(&self, patch: Value) -> Result<Value> {
            let mut st = self.state.lock().await;
            st.patches.push(patch.clone());
            if let Some(usenet) = patch.get("usenet").and_then(Value::as_object) {
                if let Some(v) = usenet.get("pause_until") {
                    st.pause_until = v.as_str().map(str::to_owned);
                }
                if let Some(v) = usenet.get("speed_limit_bytes_per_second") {
                    st.speed_limit_bps = v.as_u64();
                }
            }
            drop(st);
            self.get_redacted_config().await
        }

        async fn status_json(&self) -> Result<Value> {
            let st = self.state.lock().await;
            Ok(json!({
                "usenet": {
                    "native": {
                        "bandwidth_limit": st.speed_limit_bps,
                        "daily_quota": {
                            "limit_bytes": 1_000_000u64,
                            "charged_bytes": 1_000_000u64,
                            "blocked": true
                        },
                        "servers": [
                            {
                                "name": "primary",
                                "body_wire_bytes": 1_000_000u64,
                                "auth_rejected": st.auth_rejected_server,
                                "last_failure_class": if st.auth_rejected_server { Value::String("auth".into()) } else { Value::Null }
                            },
                            {
                                "name": "backup",
                                "body_wire_bytes": 250_000u64,
                                "auth_rejected": false,
                                "last_failure_class": Value::Null
                            }
                        ],
                        "provider_quotas": [
                            {
                                "provider_name": "primary",
                                "window": "daily",
                                "limit_bytes": 1_000_000u64,
                                "used_bytes": 1_000_000u64,
                                "remaining_bytes": 0u64,
                                "exhausted": true
                            },
                            {
                                "provider_name": "backup",
                                "window": "weekly",
                                "limit_bytes": 5_000_000u64,
                                "used_bytes": 250_000u64,
                                "remaining_bytes": 4_750_000u64,
                                "exhausted": false
                            }
                        ]
                    }
                }
            }))
        }

        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            vec![]
        }

        async fn toggle_module(&self, _: ModuleId, _: bool) -> Result<ModuleDescriptor> {
            unreachable!()
        }

        async fn require_module_enabled(&self, id: ModuleId) -> Result<()> {
            assert_eq!(id, ModuleId::Usenet);
            Ok(())
        }

        async fn usenet_queue(
            &self,
            driver: UsenetQueueDriver,
            cmd: Command,
            scope: &UsenetCompatConfig,
        ) -> Result<Value> {
            match (driver, cmd) {
                (UsenetQueueDriver::Sabnzbd, Command::Categories) => {
                    Ok(json!({ "categories": scope.categories }))
                }
                (UsenetQueueDriver::Sabnzbd, Command::List { history: false, .. }) => Ok(json!({
                    "queue": {
                        "slots": [{ "nzo_id": "SABnzbd_nzo_1", "filename": "Sample" }]
                    }
                })),
                (UsenetQueueDriver::Nzbget, Command::Status) => Ok(json!({
                    "result": {
                        "RemainingSizeLo": 1024,
                        "ServerStandBy": false
                    }
                })),
                (UsenetQueueDriver::Nzbget, Command::List { history: false, .. }) => Ok(json!({
                    "result": [{ "NZBID": 1, "NZBName": "Sample" }]
                })),
                _ => unreachable!("unexpected command in ParityUsenetControl"),
            }
        }
    }

    async fn run_parity_endpoint(
        req: Request,
        cfg: WebConfig,
        control: Arc<dyn ControlPlane>,
    ) -> (StatusCode, HeaderMap, Value) {
        let state = WebAppState {
            cfg: cfg.clone(),
            control,
            events: Default::default(),
            mcp: None,
        };
        let slots = Slots(Arc::new(Semaphore::new(1)));
        let response = endpoint(
            State(state),
            Extension(EffectiveWebConfig(Arc::new(cfg))),
            Extension(Arc::new(WebReadCache::new())),
            Extension(slots.clone()),
            req,
        )
        .await;
        assert_eq!(slots.0.available_permits(), 1);
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
        let body = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap()
        };
        (status, headers, body)
    }

    fn assert_no_secrets(body: &Value) {
        let serialized = body.to_string();
        assert!(!serialized.contains("TOP_SECRET_NNTP_PW"));
        assert!(!serialized.contains("secret_nntp_user"));
        assert!(!serialized.contains("fixture"));
    }

    #[tokio::test]
    async fn usenet_compat_surfaces_utc_quotas_failover_and_warnings_without_secrets() {
        let cfg = compat_cfg(true, false, vec!["tv", "movies"]);
        let control = Arc::new(ParityUsenetControl::new(true));

        let (status, headers, sab_queue) = run_parity_endpoint(
            sab_form("mode=queue&output=json"),
            cfg.clone(),
            control.clone(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_security_headers(&headers);
        assert_no_secrets(&sab_queue);
        assert_eq!(sab_queue["queue"]["pause_state"], "active");
        assert_eq!(sab_queue["queue"]["pause_source"], "none");
        assert_eq!(sab_queue["queue"]["have_quota"], true);
        assert_eq!(sab_queue["queue"]["quota"], 1_000_000);
        assert_eq!(sab_queue["queue"]["left_quota"], 0);
        assert_eq!(sab_queue["queue"]["quota_exhausted"], true);
        assert_eq!(sab_queue["queue"]["failover_active"], true);
        assert!(sab_queue["queue"]["quota_reset_at_utc"].is_string());

        let (status, headers, sab_stats) = run_parity_endpoint(
            sab_form("mode=server_stats&output=json"),
            cfg.clone(),
            control.clone(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_security_headers(&headers);
        assert_no_secrets(&sab_stats);
        assert_eq!(sab_stats["total"], 1_250_000);
        assert_eq!(sab_stats["failover_active"], true);
        assert_eq!(sab_stats["servers"]["primary"]["exhausted"], true);
        assert_eq!(sab_stats["servers"]["primary"]["failover_eligible"], false);
        assert_eq!(sab_stats["servers"]["backup"]["window"], "weekly");
        assert_eq!(sab_stats["servers"]["backup"]["remaining_bytes"], 4_750_000);
        assert_eq!(sab_stats["servers"]["backup"]["failover_eligible"], true);

        let (status, _, sab_cfg_misc) = run_parity_endpoint(
            sab_form("mode=get_config&section=misc&output=json"),
            cfg.clone(),
            control.clone(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_no_secrets(&sab_cfg_misc);
        assert_eq!(sab_cfg_misc["config"]["misc"]["quota_exhausted"], true);
        assert_eq!(sab_cfg_misc["config"]["misc"]["failover_active"], true);

        let (status, _, sab_cfg_servers) = run_parity_endpoint(
            sab_form("mode=get_config&section=servers&output=json"),
            cfg.clone(),
            control.clone(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_no_secrets(&sab_cfg_servers);
        assert_eq!(sab_cfg_servers["config"]["servers"][0]["name"], "primary");
        assert_eq!(sab_cfg_servers["config"]["servers"][1]["name"], "backup");

        let (status, _, sab_warnings) = run_parity_endpoint(
            sab_form("mode=warnings&output=json"),
            cfg.clone(),
            control.clone(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_no_secrets(&sab_warnings);
        let codes: Vec<&str> = sab_warnings["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|w| w["code"].as_str())
            .collect();
        assert!(codes.contains(&"quota_exhausted"));
        assert!(codes.contains(&"provider_failover_active"));
        assert!(codes.contains(&"provider_auth_rejected"));

        let (status, _, sab_status) = run_parity_endpoint(
            sab_form("mode=status&output=json"),
            cfg.clone(),
            control.clone(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_no_secrets(&sab_status);
        assert_eq!(sab_status["status"]["quota"]["exhausted"], true);
        assert_eq!(sab_status["status"]["failover_active"], true);

        let (status, headers, nzb_status) = run_parity_endpoint(
            rpc_request(json!({"id": 1, "method": "status", "params": []})),
            cfg.clone(),
            control.clone(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_security_headers(&headers);
        assert_no_secrets(&nzb_status);
        assert_eq!(nzb_status["id"], 1);
        assert_eq!(nzb_status["result"]["QuotaExhausted"], true);
        assert_eq!(nzb_status["result"]["FailoverActive"], true);
        assert_eq!(nzb_status["result"]["DownloadLimit"], 2_097_152);

        let (status, _, nzb_vols) = run_parity_endpoint(
            rpc_request(json!({"id": "vols", "method": "servervolumes", "params": []})),
            cfg.clone(),
            control.clone(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_no_secrets(&nzb_vols);
        assert_eq!(nzb_vols["result"][0]["ServerName"], "primary");
        assert_eq!(nzb_vols["result"][0]["QuotaExhausted"], true);
        assert_eq!(nzb_vols["result"][1]["ServerName"], "backup");
        assert_eq!(nzb_vols["result"][1]["QuotaWindow"], "weekly");
        assert_eq!(nzb_vols["result"][1]["FailoverEligible"], true);

        let (status, _, nzb_groups) = run_parity_endpoint(
            rpc_request(json!({"id": 2, "method": "listgroups", "params": [0]})),
            cfg,
            control,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_no_secrets(&nzb_groups);
        assert_eq!(nzb_groups["result"][0]["PauseState"], "active");
        assert_eq!(nzb_groups["result"][0]["QuotaExhausted"], true);
    }

    #[tokio::test]
    async fn usenet_compat_pause_resume_and_scheduleresume_preserve_manual_pause_and_gate_writes() {
        let ro_cfg = compat_cfg(true, false, vec!["tv"]);
        let rw_cfg = compat_cfg(true, true, vec!["tv"]);
        let control = Arc::new(ParityUsenetControl::new(false));

        // Read-only mode must negatively acknowledge all global mutators without calling patch_config.
        for fields in [
            "mode=pause",
            "mode=resume",
            "mode=scheduleresume&value=60",
            "mode=config&name=set_pause&value=10",
            "mode=config&name=speedlimit&value=1048576",
        ] {
            let (status, _, body) =
                run_parity_endpoint(sab_form(fields), ro_cfg.clone(), control.clone()).await;
            assert_eq!(status, StatusCode::OK, "{fields}");
            assert_eq!(body, json!({"status": false}), "{fields}");
        }
        for (method, params) in [
            ("pausedownload", json!([])),
            ("resumedownload", json!([])),
            ("scheduleresume", json!([60])),
            ("rate", json!([512])),
        ] {
            let (status, _, body) = run_parity_endpoint(
                rpc_request(json!({"id": 5, "method": method, "params": params})),
                ro_cfg.clone(),
                control.clone(),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{method}");
            assert_eq!(body, json!({"id": 5, "result": false}), "{method}");
        }
        assert!(control.state.lock().await.patches.is_empty());

        // Scheduled timed pause surfaces Schedule pause_source and countdown.
        let (status, _, sched) = run_parity_endpoint(
            sab_form("mode=config&name=set_pause&value=15"),
            rw_cfg.clone(),
            control.clone(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(sched["pause_state"], "scheduled_paused");
        assert_eq!(sched["pause_source"], "schedule");
        assert_eq!(sched["next_transition_countdown_secs"], 900);

        let (_, _, q_sched) = run_parity_endpoint(
            sab_form("mode=queue&output=json"),
            rw_cfg.clone(),
            control.clone(),
        )
        .await;
        assert_eq!(q_sched["queue"]["paused"], true);
        assert_eq!(q_sched["queue"]["pause_state"], "scheduled_paused");
        assert_eq!(q_sched["queue"]["pause_source"], "schedule");
        assert!(q_sched["queue"]["next_transition_at_utc"].is_string());

        // Explicit manual pause transitions to ManualPaused.
        let (status, _, manual) =
            run_parity_endpoint(sab_form("mode=pause"), rw_cfg.clone(), control.clone()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(manual["pause_state"], "manual_paused");
        assert_eq!(manual["pause_source"], "manual");
        let patches_after_manual = control.state.lock().await.patches.len();

        // Scheduled resume and timed pause transitions MUST preserve manual pause.
        let (status, _, sab_sched_resume) = run_parity_endpoint(
            sab_form("mode=scheduleresume&value=0"),
            rw_cfg.clone(),
            control.clone(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(sab_sched_resume["paused"], true);
        assert_eq!(sab_sched_resume["pause_source"], "manual");
        assert_eq!(sab_sched_resume["manual_pause_preserved"], true);

        let (status, _, sab_timed_while_manual) = run_parity_endpoint(
            sab_form("mode=config&name=set_pause&value=5"),
            rw_cfg.clone(),
            control.clone(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            sab_timed_while_manual["pause_state"],
            "manual_and_scheduled_paused"
        );
        assert_eq!(sab_timed_while_manual["pause_source"], "both");
        assert_eq!(sab_timed_while_manual["manual_pause_preserved"], true);

        let (status, _, nzb_sched_resume) = run_parity_endpoint(
            rpc_request(json!({"id": 9, "method": "scheduleresume", "params": [0]})),
            rw_cfg.clone(),
            control.clone(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(nzb_sched_resume["result"], false);
        assert_eq!(nzb_sched_resume["manual_pause_preserved"], true);
        assert_eq!(
            control.state.lock().await.patches.len(),
            patches_after_manual
        );

        // Speed limit updates via SAB and NZBGet propagate cleanly.
        let (status, _, speed) = run_parity_endpoint(
            sab_form("mode=config&name=speedlimit&value=5242880"),
            rw_cfg.clone(),
            control.clone(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(speed["speed_limit_bytes_per_second"], 5_242_880);

        let (status, _, nzb_rate) = run_parity_endpoint(
            rpc_request(json!({"id": 10, "method": "rate", "params": [1024]})),
            rw_cfg.clone(),
            control.clone(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(nzb_rate["result"], true);
        assert_eq!(control.state.lock().await.speed_limit_bps, Some(1_048_576));

        // Explicit manual resume clears manual pause.
        let (status, _, resumed) =
            run_parity_endpoint(sab_form("mode=resume"), rw_cfg.clone(), control.clone()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(resumed["paused"], false);
        assert_eq!(resumed["pause_state"], "active");
        assert_eq!(resumed["pause_source"], "none");

        // NZBGet pausedownload -> resumedownload roundtrip.
        let (status, _, p) = run_parity_endpoint(
            rpc_request(json!({"id": 11, "method": "pausedownload", "params": []})),
            rw_cfg.clone(),
            control.clone(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(p["result"], true);
        assert_eq!(
            control.state.lock().await.pause_until.as_deref(),
            Some(MANUAL_PAUSE_SENTINEL)
        );
        let (status, _, r) = run_parity_endpoint(
            rpc_request(json!({"id": 12, "method": "resumedownload", "params": []})),
            rw_cfg.clone(),
            control.clone(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(r["result"], true);
        assert_eq!(control.state.lock().await.pause_until, None);

        // Fail-closed validation on invalid config/schedule bounds.
        for bad in [
            "mode=get_config&section=secrets",
            "mode=config&name=unknown&value=1",
            "mode=config&name=set_pause&value=-1",
            "mode=config&name=speedlimit&value=99999999999999",
            "mode=scheduleresume&value=99999999999",
        ] {
            let (status, _, _) =
                run_parity_endpoint(sab_form(bad), rw_cfg.clone(), control.clone()).await;
            assert_eq!(status, BAD, "{bad}");
        }
    }

    #[tokio::test]
    async fn usenet_compat_rss_and_sorting_previews_enforce_auth_regex_and_path_confinement() {
        let cfg = compat_cfg(true, false, vec!["tv"]);
        let control = Arc::new(ParityUsenetControl::new(false));

        let rules = json!([
            {"name": "must-1080p", "action": "require", "pattern": "1080p", "match_kind": "substring"},
            {"name": "no-cam", "action": "reject", "pattern": "(?i)cam|ts", "match_kind": "regex"},
            {"name": "want-show", "action": "accept", "pattern": "^Show\\.S\\d{2}E\\d{2}", "match_kind": "regex", "categories": ["tv"]}
        ]);
        let items = json!([
            {"id": "1", "title": "Show.S01E02.1080p.WEB", "category": "tv", "size_bytes": 1000},
            {"id": "2", "title": "Show.S01E03.1080p.CAM", "category": "tv", "size_bytes": 1000},
            {"id": "3", "title": "Other.S01E04.1080p.WEB", "category": "tv", "size_bytes": 1000},
            {"id": "4", "title": "Show.S01E05.720p.WEB", "category": "tv", "size_bytes": 1000}
        ]);

        // NZBGet JSON-RPC rss_preview dry run.
        let (status, headers, nzb_rss) = run_parity_endpoint(
            rpc_request(json!({"id": "rss", "method": "rss_preview", "params": [&rules, &items]})),
            cfg.clone(),
            control.clone(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_security_headers(&headers);
        assert_eq!(nzb_rss["result"]["dry_run"], true);
        assert_eq!(nzb_rss["result"]["accepted"], 1);
        assert_eq!(nzb_rss["result"]["rejected"], 2);
        assert_eq!(nzb_rss["result"]["held"], 1);
        assert_eq!(nzb_rss["result"]["items"][0]["decision"], "accept");
        assert_eq!(nzb_rss["result"]["items"][1]["decision"], "reject");
        assert_eq!(nzb_rss["result"]["items"][2]["decision"], "hold");
        assert_eq!(nzb_rss["result"]["items"][3]["decision"], "reject");

        // SABnzbd form rss_preview dry run.
        let sab_rss_body = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("apikey", "fixture")
            .append_pair("mode", "rss_preview")
            .append_pair("rules", &rules.to_string())
            .append_pair("items", &items.to_string())
            .finish();
        let sab_rss_req = Request::post("/sabnzbd/api")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(sab_rss_body))
            .unwrap();
        let (status, _, sab_rss) =
            run_parity_endpoint(sab_rss_req, cfg.clone(), control.clone()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(sab_rss["rss_preview"]["dry_run"], true);
        assert_eq!(sab_rss["rss_preview"]["accepted"], 1);
        assert_eq!(sab_rss["rss_preview"]["rejected"], 2);
        assert_eq!(sab_rss["rss_preview"]["held"], 1);

        // Invalid regex must fail closed with HTTP 400.
        let (status, _, _) = run_parity_endpoint(
            rpc_request(json!({
                "id": "badre",
                "method": "rss_preview",
                "params": [[{"name": "broken", "action": "accept", "pattern": "(unclosed", "match_kind": "regex"}], &items]
            })),
            cfg.clone(),
            control.clone(),
        )
        .await;
        assert_eq!(status, BAD);

        // Wrong credentials must fail closed with HTTP 401 before preview evaluation.
        let mut unauth_rss =
            rpc_request(json!({"id": "unauth", "method": "rss_preview", "params": [[], []]}));
        unauth_rss.headers_mut().remove(header::AUTHORIZATION);
        let (status, _, _) =
            run_parity_endpoint(unauth_rss, cfg.clone(), Arc::new(UninvokedControlPlane)).await;
        assert_eq!(status, UNAUTHORIZED);

        // Real canonical temp directory for sorting preview confinement + symlink check.
        let tmp_base = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("monarr-sort-preview-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&tmp_base).unwrap();
        let tmp_root = tmp_base.to_str().unwrap();

        let (status, _, series_ok) = run_parity_endpoint(
            rpc_request(json!({
                "id": "sort1",
                "method": "sorting_preview",
                "params": [{
                    "name": "tv-default",
                    "kind": "series",
                    "template": "{title}/Season {season:02}/{title} - S{season:02}E{episode:02} - {episode_title}.{ext}",
                    "approved_root": tmp_root,
                    "title": "Andor",
                    "extension": "mkv",
                    "season": 1,
                    "episode": 3,
                    "episode_title": "Reckoning"
                }]
            })),
            cfg.clone(),
            control.clone(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(series_ok["result"]["safe"], true);
        assert_eq!(
            series_ok["result"]["relative_path"],
            "Andor/Season 01/Andor - S01E03 - Reckoning.mkv"
        );

        let (status, _, dated_ok) = run_parity_endpoint(
            rpc_request(json!({
                "id": "sort2",
                "method": "sorting_preview",
                "params": [{
                    "name": "daily",
                    "kind": "daily_dated",
                    "template": "{title}/{date_year}/{title} - {date}.{ext}",
                    "approved_root": tmp_root,
                    "title": "DailyNews",
                    "extension": "mp4",
                    "air_date": "2026-04-12"
                }]
            })),
            cfg.clone(),
            control.clone(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            dated_ok["result"]["relative_path"],
            "DailyNews/2026/DailyNews - 2026-04-12.mp4"
        );

        // Path traversal, drive prefix, absolute template, and unknown tokens must be rejected (400).
        for bad_req in [
            json!({"name": "bad", "kind": "movie", "template": "../escape/{title}.{ext}", "approved_root": tmp_root, "title": "Film", "extension": "mkv", "year": 2025}),
            json!({"name": "bad", "kind": "movie", "template": "/etc/passwd", "approved_root": tmp_root, "title": "Film", "extension": "mkv", "year": 2025}),
            json!({"name": "bad", "kind": "movie", "template": "C:evil/{title}.{ext}", "approved_root": tmp_root, "title": "Film", "extension": "mkv", "year": 2025}),
            json!({"name": "bad", "kind": "movie", "template": "{title}/{unknown}.{ext}", "approved_root": tmp_root, "title": "Film", "extension": "mkv", "year": 2025}),
            json!({"name": "bad", "kind": "movie", "template": "{title}.{ext}", "approved_root": tmp_root, "title": "../evil", "extension": "mkv", "year": 2025}),
            json!({"name": "bad", "kind": "movie", "template": "{title}.{ext}", "approved_root": "relative/root", "title": "Film", "extension": "mkv", "year": 2025}),
        ] {
            let (status, _, _) = run_parity_endpoint(
                rpc_request(
                    json!({"id": "badsort", "method": "sorting_preview", "params": [bad_req]}),
                ),
                cfg.clone(),
                control.clone(),
            )
            .await;
            assert_eq!(status, BAD);
        }

        #[cfg(unix)]
        {
            let link_path = tmp_base.join("SymlinkedShow");
            std::os::unix::fs::symlink("/tmp", &link_path).unwrap();
            let (status, _, _) = run_parity_endpoint(
                rpc_request(json!({
                    "id": "symlink",
                    "method": "sorting_preview",
                    "params": [{
                        "name": "link-test",
                        "kind": "movie",
                        "template": "{title}/{title}.{ext}",
                        "approved_root": tmp_root,
                        "title": "SymlinkedShow",
                        "extension": "mkv",
                        "year": 2025
                    }]
                })),
                cfg.clone(),
                control.clone(),
            )
            .await;
            assert_eq!(status, BAD);
        }

        // SABnzbd form sorting_preview happy path + traversal rejection.
        let sab_sort_ok = sab_form(&format!(
            "mode=sorting_preview&name=movies&kind=movie&template=%7Btitle%7D%20(%7Byear%7D)%2F%7Btitle%7D.%7Bext%7D&approved_root={}&title=Dune&extension=mkv&year=2024",
            tmp_base.display()
        ));
        let (status, _, body) =
            run_parity_endpoint(sab_sort_ok, cfg.clone(), control.clone()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["sorting_preview"]["safe"], true);
        assert_eq!(
            body["sorting_preview"]["relative_path"],
            "Dune (2024)/Dune.mkv"
        );

        let sab_sort_bad = sab_form(&format!(
            "mode=sorting_preview&name=movies&kind=movie&template=..%2Fescape%2F%7Btitle%7D.%7Bext%7D&approved_root={}&title=Dune&extension=mkv&year=2024",
            tmp_base.display()
        ));
        let (status, _, _) = run_parity_endpoint(sab_sort_bad, cfg, control).await;
        assert_eq!(status, BAD);

        let _ = std::fs::remove_dir_all(&tmp_base);
    }

    struct NativeUsenetTestState {
        enabled: bool,
        manual_paused: bool,
        scheduled_paused: bool,
        next_transition_at_utc: Option<String>,
        next_transition_countdown_secs: Option<u64>,
        speed_limit_bps: Option<u64>,
        quotas: Value,
        schedule: Value,
        pause_calls: usize,
        limit_calls: usize,
    }

    struct NativeUsenetTestControl {
        state: tokio::sync::Mutex<NativeUsenetTestState>,
    }

    impl NativeUsenetTestControl {
        fn new(enabled: bool) -> Self {
            Self {
                state: tokio::sync::Mutex::new(NativeUsenetTestState {
                    enabled,
                    manual_paused: false,
                    scheduled_paused: false,
                    next_transition_at_utc: None,
                    next_transition_countdown_secs: None,
                    speed_limit_bps: Some(2_097_152),
                    quotas: json!({
                        "providers": [
                            {
                                "name": "primary",
                                "priority": 0,
                                "window": "daily",
                                "limit_bytes": 1_000_000u64,
                                "used_bytes": 1_000_000u64,
                                "remaining_bytes": 0u64,
                                "exhausted": true,
                                "next_reset_at_utc": "2026-12-15T00:00:00Z",
                                "reset_countdown_secs": 3600u64,
                                "failover_eligible": false
                            },
                            {
                                "name": "backup",
                                "priority": 10,
                                "window": "weekly",
                                "limit_bytes": 5_000_000u64,
                                "used_bytes": 100_000u64,
                                "remaining_bytes": 4_900_000u64,
                                "exhausted": false,
                                "next_reset_at_utc": "2026-12-21T00:00:00Z",
                                "reset_countdown_secs": 86_400u64,
                                "failover_eligible": true
                            }
                        ]
                    }),
                    schedule: json!({ "rules": [] }),
                    pause_calls: 0,
                    limit_calls: 0,
                }),
            }
        }

        fn snapshot_pause(st: &NativeUsenetTestState, manual_pause_preserved: bool) -> Value {
            let (pause_state, pause_source) = match (st.manual_paused, st.scheduled_paused) {
                (false, false) => ("active", "none"),
                (false, true) => ("scheduled_paused", "schedule"),
                (true, false) => ("manual_paused", "manual"),
                (true, true) => ("manual_and_scheduled_paused", "both"),
            };
            json!({
                "paused": st.manual_paused || st.scheduled_paused,
                "manual_paused": st.manual_paused,
                "scheduled_paused": st.scheduled_paused,
                "pause_state": pause_state,
                "pause_source": pause_source,
                "manual_pause_preserved": manual_pause_preserved,
                "next_transition_at_utc": st.next_transition_at_utc,
                "next_transition_countdown_secs": st.next_transition_countdown_secs,
                "speed_limit_bytes_per_second": st.speed_limit_bps,
                "failover_active": true,
                "providers": st.quotas["providers"],
            })
        }
    }

    #[async_trait::async_trait]
    impl ControlPlane for NativeUsenetTestControl {
        async fn get_redacted_config(&self) -> Result<Value> {
            let tmp = std::env::temp_dir()
                .canonicalize()
                .unwrap_or_else(|_| std::env::temp_dir());
            Ok(json!({
                "storage": {
                    "media_roots": [tmp.to_string_lossy().into_owned()],
                    "download_roots": []
                }
            }))
        }
        async fn patch_config(&self, _: Value) -> Result<Value> {
            unreachable!("native usenet handlers must delegate to usenet_* methods")
        }
        async fn status_json(&self) -> Result<Value> {
            unreachable!("native usenet handlers must delegate to usenet_* methods")
        }
        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            vec![]
        }
        async fn toggle_module(&self, _: ModuleId, _: bool) -> Result<ModuleDescriptor> {
            unreachable!()
        }
        async fn require_module_enabled(&self, id: ModuleId) -> Result<()> {
            assert_eq!(id, ModuleId::Usenet);
            if self.state.lock().await.enabled {
                Ok(())
            } else {
                Err(monarr_core::MonarrError::ModuleDisabled(ModuleId::Usenet))
            }
        }
        async fn usenet_native_status(&self) -> Result<Value> {
            let st = self.state.lock().await;
            Ok(Self::snapshot_pause(&st, false))
        }
        async fn usenet_quotas_get(&self) -> Result<Value> {
            Ok(self.state.lock().await.quotas.clone())
        }
        async fn usenet_quotas_put(&self, body: Value) -> Result<Value> {
            let mut st = self.state.lock().await;
            st.quotas = body;
            Ok(st.quotas.clone())
        }
        async fn usenet_schedule_get(&self) -> Result<Value> {
            Ok(self.state.lock().await.schedule.clone())
        }
        async fn usenet_schedule_put(&self, body: Value) -> Result<Value> {
            let mut st = self.state.lock().await;
            st.schedule = body;
            Ok(st.schedule.clone())
        }
        async fn usenet_pause_set(
            &self,
            paused: bool,
            duration_secs: Option<u64>,
            clear_manual: bool,
        ) -> Result<Value> {
            let mut st = self.state.lock().await;
            st.pause_calls += 1;
            let mut preserved = false;
            if paused {
                match duration_secs {
                    None => {
                        st.manual_paused = true;
                        st.next_transition_at_utc = None;
                        st.next_transition_countdown_secs = None;
                    }
                    Some(secs) => {
                        st.scheduled_paused = true;
                        st.next_transition_at_utc = Some(
                            (chrono::Utc::now() + chrono::TimeDelta::seconds(secs as i64))
                                .to_rfc3339(),
                        );
                        st.next_transition_countdown_secs = Some(secs);
                        if st.manual_paused {
                            preserved = true;
                        }
                    }
                }
            } else {
                st.scheduled_paused = false;
                st.next_transition_at_utc = None;
                st.next_transition_countdown_secs = None;
                if clear_manual {
                    st.manual_paused = false;
                } else if st.manual_paused {
                    preserved = true;
                }
            }
            Ok(Self::snapshot_pause(&st, preserved))
        }
        async fn usenet_speed_limit_set(&self, bytes_per_second: Option<u64>) -> Result<Value> {
            let mut st = self.state.lock().await;
            st.limit_calls += 1;
            st.speed_limit_bps = bytes_per_second;
            Ok(json!({ "speed_limit_bytes_per_second": bytes_per_second }))
        }
    }

    #[tokio::test]
    async fn native_usenet_routes_work_without_compat_key_and_preserve_manual_pause() {
        use tower::ServiceExt;

        let control = Arc::new(NativeUsenetTestControl::new(true));
        let cfg = WebConfig {
            auth_token: Some("native-admin-token".into()),
            usenet_compat: UsenetCompatConfig {
                enabled: false,
                writable: false,
                api_key: None,
                categories: vec!["tv".into()],
                ..Default::default()
            },
            ..Default::default()
        };
        let state = WebAppState {
            cfg: cfg.clone(),
            control: control.clone(),
            events: Default::default(),
            mcp: None,
        };
        let app = router()
            .with_state(state)
            .layer(Extension(EffectiveWebConfig(Arc::new(cfg.clone()))))
            .layer(Extension(Arc::new(WebReadCache::new())));

        let send = |req: Request| {
            let app = app.clone();
            async move {
                let resp = app.oneshot(req).await.unwrap();
                let status = resp.status();
                let headers = resp.headers().clone();
                let bytes = to_bytes(resp.into_body(), 64 * 1024).await.unwrap();
                let body = if bytes.is_empty() {
                    Value::Null
                } else {
                    serde_json::from_slice(&bytes).unwrap()
                };
                (status, headers, body)
            }
        };

        // 1. Optional SABnzbd & NZBGet compat shims return 404 when compat key is unset.
        let (status, headers, _) = send(
            Request::post("/sabnzbd/api")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from("apikey=fixture&mode=status"))
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_security_headers(&headers);

        // 2. Native /api/v1/usenet/* enforces operator auth fail-closed (401).
        for (method, uri) in [
            (Method::GET, "/api/v1/usenet/status"),
            (Method::GET, "/api/v1/usenet/quotas"),
            (Method::PUT, "/api/v1/usenet/quotas"),
            (Method::GET, "/api/v1/usenet/schedule"),
            (Method::PUT, "/api/v1/usenet/schedule"),
            (Method::POST, "/api/v1/usenet/pause"),
            (Method::POST, "/api/v1/usenet/resume"),
            (Method::PUT, "/api/v1/usenet/limits"),
            (Method::POST, "/api/v1/usenet/rss/preview"),
            (Method::POST, "/api/v1/usenet/sorting/preview"),
        ] {
            let req = Request::builder()
                .method(method)
                .uri(uri)
                .body(Body::empty())
                .unwrap();
            let (status, headers, _) = send(req).await;
            assert_eq!(status, UNAUTHORIZED, "{uri}");
            assert_security_headers(&headers);
        }

        let auth_req = |method: Method, uri: &str, body: Value| {
            let raw = if body.is_null() {
                Body::empty()
            } else {
                Body::from(body.to_string())
            };
            Request::builder()
                .method(method)
                .uri(uri)
                .header(header::AUTHORIZATION, "Bearer native-admin-token")
                .header(header::CONTENT_TYPE, "application/json")
                .body(raw)
                .unwrap()
        };

        // 3. GET /api/v1/usenet/status surfaces pause source, countdowns, and UTC provider quotas.
        let (status, headers, body) =
            send(auth_req(Method::GET, "/api/v1/usenet/status", Value::Null)).await;
        assert_eq!(status, StatusCode::OK);
        assert_security_headers(&headers);
        assert_eq!(body["pause_state"], "active");
        assert_eq!(body["pause_source"], "none");
        assert_eq!(body["providers"][0]["exhausted"], true);
        assert_eq!(body["providers"][1]["window"], "weekly");
        assert!(!body.to_string().contains("native-admin-token"));

        // 4. Quotas & schedule GET/PUT return authoritative readback.
        let (status, _, quotas) = send(auth_req(
            Method::PUT,
            "/api/v1/usenet/quotas",
            json!({
                "providers": [{
                    "name": "primary",
                    "priority": 0,
                    "window": "monthly",
                    "limit_bytes": 10_000_000u64,
                    "used_bytes": 500_000u64,
                    "remaining_bytes": 9_500_000u64,
                    "exhausted": false,
                    "next_reset_at_utc": "2027-01-01T00:00:00Z",
                    "reset_countdown_secs": 1_500_000u64,
                    "failover_eligible": true
                }]
            }),
        ))
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(quotas["providers"][0]["window"], "monthly");

        let (status, _, quotas_read) =
            send(auth_req(Method::GET, "/api/v1/usenet/quotas", Value::Null)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(quotas_read["providers"][0]["remaining_bytes"], 9_500_000);

        let (status, _, sched) = send(auth_req(
            Method::PUT,
            "/api/v1/usenet/schedule",
            json!({ "rules": [{ "name": "night-throttle", "days": ["mon", "tue"], "start": "01:00", "end": "07:00" }] }),
        ))
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(sched["rules"][0]["name"], "night-throttle");
        let (status, _, sched_read) = send(auth_req(
            Method::GET,
            "/api/v1/usenet/schedule",
            Value::Null,
        ))
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(sched_read["rules"][0]["name"], "night-throttle");

        // 5. Manual pause is preserved across scheduled resume and timed pause, cleared by default native resume.
        let (status, _, manual) =
            send(auth_req(Method::POST, "/api/v1/usenet/pause", json!({}))).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(manual["pause_state"], "manual_paused");
        assert_eq!(manual["pause_source"], "manual");

        let (status, _, kept_resume) = send(auth_req(
            Method::POST,
            "/api/v1/usenet/resume",
            json!({ "clear_manual": false }),
        ))
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(kept_resume["paused"], true);
        assert_eq!(kept_resume["pause_source"], "manual");
        assert_eq!(kept_resume["manual_pause_preserved"], true);

        let (status, _, kept_timed) = send(auth_req(
            Method::POST,
            "/api/v1/usenet/pause",
            json!({ "duration_secs": 300 }),
        ))
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(kept_timed["pause_state"], "manual_and_scheduled_paused");
        assert_eq!(kept_timed["pause_source"], "both");
        assert_eq!(kept_timed["manual_pause_preserved"], true);
        assert_eq!(kept_timed["next_transition_countdown_secs"], 300);

        // Default native resume (empty body) defaults clear_manual=true and unpauses cleanly.
        let (status, _, resumed) =
            send(auth_req(Method::POST, "/api/v1/usenet/resume", Value::Null)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(resumed["paused"], false);
        assert_eq!(resumed["pause_state"], "active");
        assert_eq!(resumed["pause_source"], "none");

        // 6. Global speed limit PUT validates bounds and updates control plane.
        let (status, _, lim) = send(auth_req(
            Method::PUT,
            "/api/v1/usenet/limits",
            json!({ "bytes_per_second": 4_194_304u64 }),
        ))
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(lim["speed_limit_bytes_per_second"], 4_194_304);

        let (status, _, lim_bad) = send(auth_req(
            Method::PUT,
            "/api/v1/usenet/limits",
            json!({ "bytes_per_second": MAX_SPEED_LIMIT_BPS + 1 }),
        ))
        .await;
        assert_eq!(status, BAD);
        assert!(lim_bad["error"].is_string());

        for invalid in [
            json!({}),
            json!({"bytes_per_second": -1}),
            json!({"bytes_per_second": 0.5}),
        ] {
            let (status, _, _) =
                send(auth_req(Method::PUT, "/api/v1/usenet/limits", invalid)).await;
            assert_eq!(status, BAD);
        }

        // 7. Native RSS preview and Sorting preview enforce bounded regex & path confinement.
        let (status, _, rss) = send(auth_req(
            Method::POST,
            "/api/v1/usenet/rss/preview",
            json!({
                "rules": [
                    { "name": "want-1080p", "action": "accept", "pattern": "1080p", "match_kind": "substring" }
                ],
                "items": [
                    { "id": "a", "title": "Series.S01E01.1080p", "category": "tv" },
                    { "id": "b", "title": "Series.S01E02.720p", "category": "tv" }
                ]
            }),
        ))
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(rss["dry_run"], true);
        assert_eq!(rss["accepted"], 1);
        assert_eq!(rss["held"], 1);

        let tmp_base = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("monarr-native-sort-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&tmp_base).unwrap();
        let tmp_root = tmp_base.to_str().unwrap();

        let (status, _, sort_ok) = send(auth_req(
            Method::POST,
            "/api/v1/usenet/sorting/preview",
            json!({
                "name": "movies",
                "kind": "movie",
                "template": "{title} ({year})/{title}.{ext}",
                "approved_root": tmp_root,
                "title": "Arrival",
                "extension": "mkv",
                "year": 2016
            }),
        ))
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(sort_ok["safe"], true);
        assert_eq!(sort_ok["relative_path"], "Arrival (2016)/Arrival.mkv");

        let (status, _, _) = send(auth_req(
            Method::POST,
            "/api/v1/usenet/sorting/preview",
            json!({
                "name": "escape",
                "kind": "movie",
                "template": "../etc/passwd",
                "approved_root": tmp_root,
                "title": "Arrival",
                "extension": "mkv",
                "year": 2016
            }),
        ))
        .await;
        assert_eq!(status, BAD);
        let _ = std::fs::remove_dir_all(&tmp_base);

        // 8. When compat IS enabled, SAB/NZBGet compat delegates directly to usenet_* methods.
        let compat_rw = compat_cfg(true, true, vec!["tv"]);
        let (status, _, sab_p) =
            run_parity_endpoint(sab_form("mode=pause"), compat_rw.clone(), control.clone()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(sab_p["pause_state"], "manual_paused");

        let (status, _, nzb_sr) = run_parity_endpoint(
            rpc_request(json!({"id": 77, "method": "scheduleresume", "params": [0]})),
            compat_rw.clone(),
            control.clone(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(nzb_sr["result"], false);
        assert_eq!(nzb_sr["manual_pause_preserved"], true);

        let (status, _, sab_st) = run_parity_endpoint(
            sab_form("mode=status&output=json"),
            compat_rw,
            control.clone(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(sab_st["status"]["pause_source"], "manual");
        assert_eq!(sab_st["status"]["servers"]["primary"]["window"], "monthly");
        {
            let st = control.state.lock().await;
            assert_eq!(st.pause_calls, 6);
            assert_eq!(st.limit_calls, 1);
        }

        // 9. Disabled Usenet module fails closed with 503 + security headers.
        control.state.lock().await.enabled = false;
        let (status, headers, body) =
            send(auth_req(Method::GET, "/api/v1/usenet/status", Value::Null)).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_security_headers(&headers);
        assert_eq!(body["code"], "module_disabled");
    }

    #[tokio::test]
    async fn web_p0_06_and_compat_p1_08_unauth_does_not_hold_slots_and_marks_auth_failed() {
        let cfg = compat_cfg(true, true, vec!["tv"]);
        let control = Arc::new(UninvokedControlPlane);
        let req = Request::builder()
            .method(Method::POST)
            .uri("/nzbget/jsonrpc")
            .header(header::AUTHORIZATION, "Basic d3Jvbmc6d3Jvbmc=")
            .header(header::CONTENT_TYPE, "application/json")
            .body(axum::body::Body::from(
                r#"{"id":1,"method":"version","params":[]}"#,
            ))
            .unwrap();
        let (status, headers, _) = run_parity_endpoint(req, cfg.clone(), control.clone()).await;
        assert_eq!(status, UNAUTHORIZED);
        assert_eq!(
            headers
                .get("x-monarr-auth-failed")
                .and_then(|v| v.to_str().ok()),
            Some("1")
        );

        let bad_sab = Request::builder()
            .method(Method::POST)
            .uri("/sabnzbd/api")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(axum::body::Body::from("mode=version&apikey=wrong"))
            .unwrap();
        let (status, headers, _) = run_parity_endpoint(bad_sab, cfg, control).await;
        assert_eq!(status, UNAUTHORIZED);
        assert_eq!(
            headers
                .get("x-monarr-auth-failed")
                .and_then(|v| v.to_str().ok()),
            Some("1")
        );
    }

    #[test]
    fn compat_p1_09_sorting_preview_rejects_outside_roots_uniformly() {
        let allowed = vec![std::env::temp_dir()
            .canonicalize()
            .unwrap_or_else(|_| std::env::temp_dir())];
        let mk_req = |root: &str| SortingPreviewRequest {
            name: "test".into(),
            kind: "movie".into(),
            template: "{title}.{ext}".into(),
            approved_root: root.into(),
            title: "Film".into(),
            extension: "mkv".into(),
            year: Some(2026),
            season: None,
            episode: None,
            episode_title: None,
            air_date: None,
            quality: None,
        };
        let e1 = evaluate_sorting_preview_report(&mk_req("/etc/passwd"), &allowed).unwrap_err();
        let e2 =
            evaluate_sorting_preview_report(&mk_req("/etc/nonexistent"), &allowed).unwrap_err();
        assert_eq!(err_status(&e1), StatusCode::FORBIDDEN);
        assert_eq!(err_status(&e2), StatusCode::FORBIDDEN);
        assert_eq!(e1.to_string(), e2.to_string());
    }

    #[tokio::test]
    async fn compat_p2_06_sab_speedlimit_parses_k_m_and_percent() {
        let cfg = compat_cfg(true, true, vec!["tv"]);
        let control = Arc::new(ParityUsenetControl::new(false));
        let (st_k, _, b_k) = run_parity_endpoint(
            sab_form("mode=config&name=speedlimit&value=512K"),
            cfg.clone(),
            control.clone(),
        )
        .await;
        assert_eq!(st_k, StatusCode::OK);
        assert_eq!(b_k["speed_limit_bytes_per_second"], 512 * 1024);

        let (st_m, _, b_m) = run_parity_endpoint(
            sab_form("mode=config&name=speedlimit&value=10M"),
            cfg.clone(),
            control.clone(),
        )
        .await;
        assert_eq!(st_m, StatusCode::OK);
        assert_eq!(b_m["speed_limit_bytes_per_second"], 10 * 1024 * 1024);

        let (st_p, _, b_p) = run_parity_endpoint(
            sab_form("mode=config&name=speedlimit&value=50%"),
            cfg,
            control,
        )
        .await;
        assert_eq!(st_p, StatusCode::OK);
        assert_eq!(b_p["speed_limit_bytes_per_second"], 5 * 1024 * 1024);
    }
}
