//! Zero-JS `<video>` fragmented-MP4 live/VOD player & browser file-download streaming endpoints.
//!
//! Authentication is strictly fail-closed: requests must carry either the middleware-verified
//! internal session nonce header (injected only for authenticated admin principals) or a short-lived
//! Vault-HMAC `wt_` watch grant scoped to `(scope, resource_id)`.

use crate::ingest::xtream::{build_xc_stream_url, fetch_xc_series_info_json, parse_json_string_id};
use crate::ingest::{load_source_secret, sanitize_container_ext};
use crate::protocols::auth::{
    ct_eq_bytes, resolve_effective_stream_profile, unauthorized_response,
};
use crate::proxy::ingest_pipe::add_source_headers;
use crate::proxy::{ClientConnectMeta, PassthroughGuard, SubscribeOutcome};
use crate::LiveTvEngine;
use axum::body::Body;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use bytes::Bytes;
use futures::{Stream, StreamExt};
use monarr_core::{MonarrError, Result};
use monarr_db::livetv::{
    decrypt_livetv_stream_url, LiveTvChannelRow, LiveTvStreamProfileRow, LiveTvVodMappingRow,
};
use monarr_kernel::ffmpeg::{build_live_fmp4_args, parse_hwaccel_override, redact_ffmpeg_argv};
use monarr_kernel::{
    send_with_ssrf_redirects_with_policy, AdmissionPermit, IpScopePolicy, MemoryPressureLevel,
    MAX_SSRF_REDIRECT_HOPS,
};
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashMap;
use std::pin::Pin;
use std::process::Stdio;
use std::sync::LazyLock;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::process::Child;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinHandle;
use tokio_util::io::ReaderStream;
use tracing::{debug, warn};
use zeroize::Zeroizing;

/// Bounded concurrency cap for lightweight fMP4 remux ffmpeg subprocesses so concurrent browser
/// viewers cannot fork-bomb while avoiding deadlock with StreamHub's heavy transcode semaphore.
static WEB_REMUX_SEM: LazyLock<std::sync::Arc<Semaphore>> =
    LazyLock::new(|| std::sync::Arc::new(Semaphore::new(4)));

#[derive(Clone)]
struct WebPlayerState {
    engine: LiveTvEngine,
    session_hdr_name: &'static str,
    session_hdr_nonce: &'static str,
}

#[derive(Debug, Deserialize, Default)]
pub struct WatchQuery {
    #[serde(default)]
    pub mode: Option<String>,
    #[serde(default)]
    pub wt: Option<String>,
    #[serde(default)]
    pub episode_id: Option<String>,
}

/// Resolved upstream media target for IPTV VOD movies and series episodes.
pub struct ResolvedVodMedia {
    pub mapping: LiveTvVodMappingRow,
    pub source_id: String,
    pub max_connections: usize,
    pub allow_private_ip: bool,
    pub user_agent: Option<String>,
    /// Custom headers of the source, only for the origin of `upstream_url`.
    pub headers: HashMap<String, String>,
    pub upstream_url: Zeroizing<String>,
    pub container_ext: String,
    pub title: String,
}

/// Mounted inside `monarr-web` behind `session_rbac_middleware` and `ModuleId::LiveTv` gate.
pub fn admin_stream_router(
    engine: LiveTvEngine,
    session_hdr_name: &'static str,
    session_hdr_nonce: &'static str,
) -> Router {
    let st = WebPlayerState {
        engine,
        session_hdr_name,
        session_hdr_nonce,
    };
    Router::new()
        .route(
            "/api/v1/livetv/channels/{id}/watch",
            get(watch_channel_handler),
        )
        .route("/api/v1/livetv/vod/{id}/watch", get(watch_vod_handler))
        .route(
            "/api/v1/livetv/vod/{id}/download",
            get(download_vod_handler),
        )
        .with_state(st)
}

fn authorize_web_watch(
    st: &WebPlayerState,
    headers: &HeaderMap,
    wt: Option<&str>,
    scope: &str,
    resource_id: &str,
) -> std::result::Result<(), Response> {
    let has_admin_hdr = headers
        .get(st.session_hdr_name)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| ct_eq_bytes(v.as_bytes(), st.session_hdr_nonce.as_bytes()));
    if has_admin_hdr {
        return Ok(());
    }
    if let Some(tok) = wt.map(str::trim).filter(|s| !s.is_empty()) {
        if st
            .engine
            .hub()
            .verify_web_watch_token(tok, scope, resource_id)
        {
            return Ok(());
        }
    }
    Err(unauthorized_response("unauthorized"))
}

fn parse_watch_mode(raw: Option<&str>) -> std::result::Result<&'static str, Response> {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        None | Some("remux") => Ok("remux"),
        Some("transcode") => Ok("transcode"),
        Some(other) => Err((
            StatusCode::BAD_REQUEST,
            format!("invalid playback mode '{other}' (expected 'remux' or 'transcode')"),
        )
            .into_response()),
    }
}

fn map_error_response(err: MonarrError) -> Response {
    match err {
        MonarrError::RateLimited { retry_after_ms } => {
            let secs = (retry_after_ms / 1000).max(1);
            let mut resp = (
                StatusCode::TOO_MANY_REQUESTS,
                format!("provider/client slot saturated; retry after {retry_after_ms}ms"),
            )
                .into_response();
            if let Ok(hv) = HeaderValue::from_str(&secs.to_string()) {
                resp.headers_mut().insert(header::RETRY_AFTER, hv);
            }
            resp
        }
        MonarrError::NotFound(msg) => (StatusCode::NOT_FOUND, msg).into_response(),
        MonarrError::Parse(msg) => (StatusCode::BAD_REQUEST, msg).into_response(),
        MonarrError::Policy(msg) => (StatusCode::SERVICE_UNAVAILABLE, msg).into_response(),
        other => (StatusCode::BAD_GATEWAY, monarr_kernel::redact_error(&other)).into_response(),
    }
}

async fn watch_channel_handler(
    State(st): State<WebPlayerState>,
    AxumPath(id): AxumPath<String>,
    Query(q): Query<WatchQuery>,
    method: Method,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = authorize_web_watch(&st, &headers, q.wt.as_deref(), "channel", &id) {
        return resp;
    }
    let mode = match parse_watch_mode(q.mode.as_deref()) {
        Ok(m) => m,
        Err(resp) => return resp,
    };
    let channel = match st.engine.db().get_livetv_channel(&id).await {
        Ok(Some(ch)) if ch.enabled => ch,
        Ok(_) => return (StatusCode::NOT_FOUND, "Live TV channel not found").into_response(),
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                monarr_kernel::redact_error(&e),
            )
                .into_response()
        }
    };
    let hw_accel = parse_hwaccel_override(None, st.engine.config().hw_accel);
    if let Some(resp) = crate::playout::try_open_playout_stream_response(
        &st.engine,
        &channel,
        crate::playout::PlayoutStreamOutput::WebFmp4 {
            mode_transcode: mode == "transcode",
            hw_accel,
        },
        method == Method::HEAD,
    )
    .await
    {
        return resp;
    }
    if method == Method::HEAD {
        return fmp4_head_response();
    }
    open_live_fmp4_stream(&st.engine, &channel, mode).await
}

async fn watch_vod_handler(
    State(st): State<WebPlayerState>,
    AxumPath(id): AxumPath<String>,
    Query(q): Query<WatchQuery>,
    method: Method,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = authorize_web_watch(&st, &headers, q.wt.as_deref(), "vod", &id) {
        return resp;
    }
    let mode = match parse_watch_mode(q.mode.as_deref()) {
        Ok(m) => m,
        Err(resp) => return resp,
    };
    let resolved = match resolve_vod_media(&st.engine, &id, q.episode_id.as_deref()).await {
        Ok(r) => r,
        Err(e) => return map_error_response(e),
    };
    if method == Method::HEAD {
        return fmp4_head_response();
    }
    let range_hdr = sanitize_range_header(headers.get(header::RANGE));
    open_vod_watch_stream(&st.engine, resolved, mode, range_hdr).await
}

async fn download_vod_handler(
    State(st): State<WebPlayerState>,
    AxumPath(id): AxumPath<String>,
    Query(q): Query<WatchQuery>,
    method: Method,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = authorize_web_watch(&st, &headers, q.wt.as_deref(), "vod_download", &id) {
        return resp;
    }
    let resolved = match resolve_vod_media(&st.engine, &id, q.episode_id.as_deref()).await {
        Ok(r) => r,
        Err(e) => return map_error_response(e),
    };
    let filename = sanitize_download_filename(&resolved.title, &resolved.container_ext);
    if method == Method::HEAD {
        let mut resp = Response::new(Body::empty());
        *resp.status_mut() = StatusCode::OK;
        set_download_headers(resp.headers_mut(), &filename, None);
        return resp;
    }
    open_vod_download_response(&st.engine, resolved, filename).await
}

fn fmp4_head_response() -> Response {
    let mut resp = Response::new(Body::empty());
    *resp.status_mut() = StatusCode::OK;
    set_fmp4_stream_headers(resp.headers_mut());
    resp
}

pub(crate) fn set_fmp4_stream_headers(headers: &mut HeaderMap) {
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("video/mp4"));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert("x-accel-buffering", HeaderValue::from_static("no"));
}

fn set_download_headers(headers: &mut HeaderMap, filename: &str, content_length: Option<&str>) {
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    if let Ok(hv) = HeaderValue::from_str(&format!("attachment; filename=\"{filename}\"")) {
        headers.insert(header::CONTENT_DISPOSITION, hv);
    }
    if let Some(len) = content_length {
        if let Ok(hv) = HeaderValue::from_str(len) {
            headers.insert(header::CONTENT_LENGTH, hv);
        }
    }
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert("x-accel-buffering", HeaderValue::from_static("no"));
}

/// Choose a non-redirect, non-HLS `StreamHub` profile so web/DVR always consume aligned TS packets.
pub(crate) async fn resolve_buffered_ts_profile(
    engine: &LiveTvEngine,
    channel: &LiveTvChannelRow,
) -> Result<LiveTvStreamProfileRow> {
    let profile = resolve_effective_stream_profile(engine.db(), channel, None, None).await?;
    if !profile.kind.eq_ignore_ascii_case("redirect")
        && !profile.output_format.eq_ignore_ascii_case("hls")
    {
        return Ok(profile);
    }
    if let Ok(Some(direct)) = engine.db().get_livetv_stream_profile("direct").await {
        if !direct.kind.eq_ignore_ascii_case("redirect")
            && !direct.output_format.eq_ignore_ascii_case("hls")
        {
            return Ok(direct);
        }
    }
    Ok(LiveTvStreamProfileRow {
        id: "web-direct-ts".into(),
        name: "Web Direct TS".into(),
        kind: "direct_ts".into(),
        output_format: "mpegts".into(),
        audio_codec: "copy".into(),
        hw_accel_override: None,
        ffmpeg_args_json: "[]".into(),
        user_agent_override: None,
        startup_timeout_secs: profile.startup_timeout_secs.max(10),
        read_timeout_secs: profile.read_timeout_secs.max(15),
        allow_redirect_expose: false,
        is_default: false,
        created_at: profile.created_at,
        updated_at: profile.updated_at,
    })
}

async fn open_live_fmp4_stream(
    engine: &LiveTvEngine,
    channel: &LiveTvChannelRow,
    mode: &str,
) -> Response {
    let hw_accel = parse_hwaccel_override(None, engine.config().hw_accel);
    let (transcode_permit, remux_permit) = if mode == "transcode" {
        if engine.memory().pressure_level() != MemoryPressureLevel::Normal {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                "blocking transcode playback under Soft/Hard memory pressure",
            )
                .into_response();
        }
        match engine.admission().acquire_ffmpeg().await {
            Ok(p) => (Some(p), None),
            Err(e) => return map_error_response(e),
        }
    } else {
        if engine.memory().pressure_level() == MemoryPressureLevel::Hard {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                "blocking remux playback under Hard memory pressure",
            )
                .into_response();
        }
        match std::sync::Arc::clone(&WEB_REMUX_SEM).try_acquire_owned() {
            Ok(p) => (None, Some(p)),
            Err(_) => {
                return (
                    StatusCode::TOO_MANY_REQUESTS,
                    "web remux slots saturated; retry shortly",
                )
                    .into_response()
            }
        }
    };

    let profile = match resolve_buffered_ts_profile(engine, channel).await {
        Ok(p) => p,
        Err(e) => return map_error_response(e),
    };

    let client = ClientConnectMeta {
        token_id: None,
        client_name: "monarr-web-player".into(),
        client_ip: "127.0.0.1".into(),
        protocol: "web-fmp4".into(),
        max_concurrent_streams: 8,
        is_admin: true,
        requested_session_id: None,
        owner_key: Some("web-admin".into()),
        priority: 0,
    };

    let ready_timeout = Duration::from_secs(profile.startup_timeout_secs.clamp(2, 60) as u64);
    let handle = match engine
        .hub()
        .subscribe_channel_ready(channel, &profile, client, ready_timeout)
        .await
    {
        Ok(SubscribeOutcome::Stream(h)) => *h,
        Ok(SubscribeOutcome::Redirect(_)) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                "web player cannot consume redirect stream profile",
            )
                .into_response();
        }
        Err(e) => return map_error_response(e),
    };

    if mode == "remux" {
        return web_transport_response(
            &engine.config().ffmpeg_bin,
            handle.into_byte_stream(),
            remux_permit,
            false,
        )
        .await;
    }
    let args = build_live_fmp4_args("pipe:0", mode, hw_accel);
    spawn_ffmpeg_fmp4_response(
        &engine.config().ffmpeg_bin,
        &args,
        transcode_permit,
        remux_permit,
        Fmp4PipeSource::LiveChannel(handle.into_byte_stream()),
    )
    .await
}

type TsSource = Pin<Box<dyn Stream<Item = std::io::Result<Bytes>> + Send>>;

struct NativeWebStream {
    source: TsSource,
    mux: Option<crate::transport::live::Live>,
    _permit: Option<OwnedSemaphorePermit>,
}

impl NativeWebStream {
    async fn fragment(
        &mut self,
        mut replay: Option<&mut Vec<Bytes>>,
    ) -> std::io::Result<Option<Bytes>> {
        use std::io::Error;
        let mut buffered = 0;
        while let Some(mut mux) = self.mux.take() {
            let chunk = self.source.next().await.transpose()?;
            let end = chunk.is_none();
            if let (Some(saved), Some(data)) = (&mut replay, &chunk) {
                buffered += data.len();
                saved.push(data.clone());
                if buffered > 8 * 1024 * 1024 || saved.len() > 32768 {
                    return Err(Error::other("no compatible TV program in startup buffer"));
                }
            }
            let (mux, result) = tokio::task::spawn_blocking(move || {
                let result = mux.push(chunk.as_deref());
                (mux, result)
            })
            .await
            .map_err(Error::other)?;
            if !end {
                self.mux = Some(mux);
            }
            if let Some(bytes) = result.map_err(Error::other)? {
                return Ok(Some(Bytes::from(bytes)));
            }
        }
        Ok(None)
    }
}

/// Startup is reversible. On incompatible media, replay every consumed byte
/// into the compatibility muxer without opening a second provider connection.
async fn web_transport_response(
    bin: &str,
    source: TsSource,
    permit: Option<OwnedSemaphorePermit>,
    virtual_channel: bool,
) -> Response {
    use std::io::Error;
    let mut state = NativeWebStream {
        source,
        mux: Some(crate::transport::live::Live::new(virtual_channel)),
        _permit: permit,
    };
    let mut replay = Vec::new();
    let Ok(Ok(Some(first))) =
        tokio::time::timeout(FFMPEG_STARTUP_TIMEOUT, state.fragment(Some(&mut replay))).await
    else {
        let source = futures::stream::iter(replay.into_iter().map(Ok)).chain(state.source);
        let args = build_live_fmp4_args("pipe:0", "remux", monarr_core::config::HwAccelMode::None);
        return spawn_ffmpeg_fmp4_response(
            bin,
            &args,
            None,
            state._permit,
            Fmp4PipeSource::LiveChannel(Box::pin(source)),
        )
        .await;
    };
    let stream =
        futures::stream::try_unfold((state, Some(first)), |(mut state, first)| async move {
            let chunk = if first.is_some() {
                first
            } else {
                tokio::time::timeout(FFMPEG_IDLE_CHUNK_TIMEOUT, state.fragment(None))
                    .await
                    .map_err(Error::other)??
            };
            Ok::<_, Error>(chunk.map(|bytes| (bytes, (state, None))))
        });
    let mut response = Response::new(Body::from_stream(stream));
    set_fmp4_stream_headers(response.headers_mut());
    response
}

#[cfg(unix)]
pub(crate) async fn virtual_web_response(bin: &str, body: Body) -> Response {
    let stream = body
        .into_data_stream()
        .map(|r| r.map_err(std::io::Error::other));
    web_transport_response(bin, Box::pin(stream), None, true).await
}

enum Fmp4PipeSource {
    LiveChannel(TsSource),
    VodResponse(Box<(reqwest::Response, PassthroughGuard)>),
    #[cfg(test)]
    Empty,
}

struct AbortOnDrop(JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

const FFMPEG_STARTUP_TIMEOUT: Duration = Duration::from_secs(10);
const FFMPEG_IDLE_CHUNK_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_FFMPEG_STDERR_BYTES: usize = 4 * 1024;

struct Fmp4StreamState {
    first_chunk: Option<Bytes>,
    reader: ReaderStream<tokio::process::ChildStdout>,
    child: Child,
    _feeder: AbortOnDrop,
    _stderr_drain: AbortOnDrop,
    stderr_buf: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
    idle_timeout: Duration,
    _permit: Option<AdmissionPermit>,
    _remux_permit: Option<OwnedSemaphorePermit>,
}

fn sanitize_ffmpeg_stderr_reason(raw: &[u8], fallback: &str) -> String {
    let text = String::from_utf8_lossy(raw);
    let last_line = text
        .lines()
        .rev()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or(fallback);
    let redacted = monarr_core::redact_embedded_urls(last_line);
    let clean: String = redacted
        .chars()
        .filter(|c| !c.is_control())
        .take(240)
        .collect();
    if clean.trim().is_empty() {
        fallback.to_string()
    } else {
        clean
    }
}

async fn spawn_ffmpeg_fmp4_response(
    ffmpeg_bin: &str,
    args: &[String],
    permit: Option<AdmissionPermit>,
    remux_permit: Option<OwnedSemaphorePermit>,
    source: Fmp4PipeSource,
) -> Response {
    spawn_ffmpeg_fmp4_response_with_timeouts(
        ffmpeg_bin,
        args,
        permit,
        remux_permit,
        source,
        FFMPEG_STARTUP_TIMEOUT,
        FFMPEG_IDLE_CHUNK_TIMEOUT,
    )
    .await
}

async fn spawn_ffmpeg_fmp4_response_with_timeouts(
    ffmpeg_bin: &str,
    args: &[String],
    permit: Option<AdmissionPermit>,
    remux_permit: Option<OwnedSemaphorePermit>,
    source: Fmp4PipeSource,
    startup_timeout: Duration,
    idle_timeout: Duration,
) -> Response {
    debug!(
        bin = %ffmpeg_bin,
        argv = ?redact_ffmpeg_argv(args),
        "spawning web fMP4 ffmpeg pipeline"
    );

    let mut cmd = crate::dvr::sanitized_ffmpeg_command(ffmpeg_bin);
    for key in ["NVIDIA_VISIBLE_DEVICES", "NVIDIA_DRIVER_CAPABILITIES"] {
        if let Some(val) = std::env::var_os(key) {
            cmd.env(key, val);
        }
    }
    #[cfg(unix)]
    cmd.process_group(0);
    cmd.args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                format!("ffmpeg binary '{ffmpeg_bin}' not found; install ffmpeg for web playback"),
            )
                .into_response();
        }
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("failed to spawn ffmpeg '{ffmpeg_bin}': {e}"),
            )
                .into_response();
        }
    };

    let Some(mut stdin) = child.stdin.take() else {
        let _ = child.kill().await;
        let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
        return (StatusCode::INTERNAL_SERVER_ERROR, "ffmpeg stdin missing").into_response();
    };
    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill().await;
        let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
        return (StatusCode::INTERNAL_SERVER_ERROR, "ffmpeg stdout missing").into_response();
    };
    let Some(mut stderr) = child.stderr.take() else {
        let _ = child.kill().await;
        let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
        return (StatusCode::INTERNAL_SERVER_ERROR, "ffmpeg stderr missing").into_response();
    };

    // Capture a bounded 4 KiB tail of stderr while draining to EOF so ffmpeg never blocks on pipe backpressure.
    let stderr_buf = std::sync::Arc::new(std::sync::Mutex::new(Vec::<u8>::with_capacity(
        MAX_FFMPEG_STDERR_BYTES,
    )));
    let stderr_buf_writer = std::sync::Arc::clone(&stderr_buf);
    let stderr_handle = tokio::spawn(async move {
        use tokio::io::AsyncReadExt;
        let mut chunk = [0u8; 1024];
        while let Ok(n) = stderr.read(&mut chunk).await {
            if n == 0 {
                break;
            }
            if let Ok(mut guard) = stderr_buf_writer.lock() {
                if n >= MAX_FFMPEG_STDERR_BYTES {
                    guard.clear();
                    guard.extend_from_slice(&chunk[n - MAX_FFMPEG_STDERR_BYTES..n]);
                } else {
                    let overflow = (guard.len() + n).saturating_sub(MAX_FFMPEG_STDERR_BYTES);
                    if overflow > 0 {
                        guard.drain(..overflow);
                    }
                    guard.extend_from_slice(&chunk[..n]);
                }
            }
        }
    });

    let feeder_handle = tokio::spawn(async move {
        match source {
            Fmp4PipeSource::LiveChannel(mut handle) => {
                while let Some(Ok(chunk)) = handle.next().await {
                    if stdin.write_all(&chunk).await.is_err() {
                        break;
                    }
                }
            }
            Fmp4PipeSource::VodResponse(boxed) => {
                let (mut resp, guard) = *boxed;
                let kick = guard.kick_token();
                loop {
                    tokio::select! {
                        biased;
                        _ = kick.cancelled() => break,
                        res = tokio::time::timeout(Duration::from_secs(30), resp.chunk()) => {
                            match res {
                                Ok(Ok(Some(bytes))) => {
                                    guard.record_bytes(bytes.len() as u64);
                                    if stdin.write_all(&bytes).await.is_err() {
                                        break;
                                    }
                                }
                                Ok(Ok(None)) | Ok(Err(_)) | Err(_) => break,
                            }
                        }
                    }
                }
            }
            #[cfg(test)]
            Fmp4PipeSource::Empty => {}
        }
        let _ = stdin.shutdown().await;
    });

    let mut reader = ReaderStream::with_capacity(stdout, 64 * 1024);
    let first_res = tokio::time::timeout(startup_timeout, async {
        while let Some(item) = reader.next().await {
            match item {
                Ok(bytes) if !bytes.is_empty() => return Ok(bytes),
                Ok(_) => continue,
                Err(e) => return Err(format!("ffmpeg stdout read error: {e}")),
            }
        }
        Err("ffmpeg exited before producing fMP4 media header".to_string())
    })
    .await;

    let first_chunk = match first_res {
        Ok(Ok(bytes)) => bytes,
        Ok(Err(fallback)) => {
            feeder_handle.abort();
            let _ = child.kill().await;
            let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
            let _ = tokio::time::timeout(Duration::from_millis(200), stderr_handle).await;
            let raw_err = stderr_buf.lock().map(|g| g.clone()).unwrap_or_default();
            let detail = sanitize_ffmpeg_stderr_reason(&raw_err, &fallback);
            warn!(error = %detail, "web fMP4 ffmpeg failed before first media chunk");
            return (
                StatusCode::BAD_GATEWAY,
                format!("fMP4 transcode/remux startup failed: {detail}"),
            )
                .into_response();
        }
        Err(_) => {
            feeder_handle.abort();
            let _ = child.kill().await;
            let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
            stderr_handle.abort();
            let raw_err = stderr_buf.lock().map(|g| g.clone()).unwrap_or_default();
            let fallback = format!(
                "ffmpeg produced no output within {}s startup window",
                startup_timeout.as_secs().max(1)
            );
            let detail = sanitize_ffmpeg_stderr_reason(&raw_err, &fallback);
            warn!(error = %detail, "web fMP4 ffmpeg timed out before first media chunk");
            return (
                StatusCode::BAD_GATEWAY,
                format!("fMP4 transcode/remux startup timed out: {detail}"),
            )
                .into_response();
        }
    };

    let state = Fmp4StreamState {
        first_chunk: Some(first_chunk),
        reader,
        child,
        _feeder: AbortOnDrop(feeder_handle),
        _stderr_drain: AbortOnDrop(stderr_handle),
        stderr_buf,
        idle_timeout,
        _permit: permit,
        _remux_permit: remux_permit,
    };

    let stream: Pin<Box<dyn Stream<Item = std::result::Result<Bytes, std::io::Error>> + Send>> =
        Box::pin(futures::stream::unfold(state, |mut st| async move {
            if let Some(first) = st.first_chunk.take() {
                return Some((Ok(first), st));
            }
            match tokio::time::timeout(st.idle_timeout, st.reader.next()).await {
                Ok(Some(Ok(bytes))) => Some((Ok(bytes), st)),
                Ok(Some(Err(e))) => {
                    warn!(error = %e, "ffmpeg stdout read error");
                    let _ = st.child.kill().await;
                    let _ = tokio::time::timeout(Duration::from_secs(2), st.child.wait()).await;
                    None
                }
                Ok(None) => {
                    let _ = tokio::time::timeout(Duration::from_secs(2), st.child.wait()).await;
                    None
                }
                Err(_) => {
                    let raw_err = st.stderr_buf.lock().map(|g| g.clone()).unwrap_or_default();
                    let snippet = sanitize_ffmpeg_stderr_reason(&raw_err, "no stderr output");
                    warn!(
                        idle_secs = st.idle_timeout.as_secs_f64(),
                        stderr = %snippet,
                        "web fMP4 ffmpeg stream idle timeout; terminating child and releasing permit"
                    );
                    let _ = st.child.kill().await;
                    let _ = tokio::time::timeout(Duration::from_secs(2), st.child.wait()).await;
                    None
                }
            }
        }));

    let mut resp = Response::new(Body::from_stream(stream));
    *resp.status_mut() = StatusCode::OK;
    set_fmp4_stream_headers(resp.headers_mut());
    resp
}

/// Find a matching episode in an Xtream `get_series_info` payload (supports both object-keyed and
/// array layouts), returning `(container_extension, optional_episode_title)`.
pub fn find_episode_metadata(
    series_info: &Value,
    episode_id: &str,
) -> Option<(String, Option<String>)> {
    let target = episode_id.trim();
    if target.is_empty() {
        return None;
    }
    let episodes = series_info.get("episodes")?;
    let inspect_list = |arr: &[Value]| -> Option<(String, Option<String>)> {
        for ep in arr {
            let matches = parse_json_string_id(ep.get("id")).is_some_and(|id| id == target);
            if matches {
                let ext = sanitize_container_ext(
                    ep.get("container_extension").and_then(Value::as_str),
                    "mkv",
                );
                let title = ep
                    .get("title")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                return Some((ext, title));
            }
        }
        None
    };

    match episodes {
        Value::Object(seasons) => {
            for season_val in seasons.values() {
                if let Some(arr) = season_val.as_array() {
                    if let Some(found) = inspect_list(arr) {
                        return Some(found);
                    }
                }
            }
            None
        }
        Value::Array(list) => {
            if let Some(found) = inspect_list(list) {
                return Some(found);
            }
            for item in list {
                if let Some(arr) = item.as_array() {
                    if let Some(found) = inspect_list(arr) {
                        return Some(found);
                    }
                }
            }
            None
        }
        _ => None,
    }
}

/// Shared VOD movie / series-episode resolver reused by `web_player` and the background `vod` queue.
pub async fn resolve_vod_media(
    engine: &LiveTvEngine,
    vod_id: &str,
    episode_id: Option<&str>,
) -> Result<ResolvedVodMedia> {
    let mapping = engine
        .db()
        .get_livetv_vod_mapping(vod_id)
        .await?
        .filter(|m| m.enabled)
        .ok_or_else(|| MonarrError::NotFound(format!("VOD item '{vod_id}' not found")))?;

    let source = engine
        .db()
        .get_livetv_source(&mapping.source_id)
        .await?
        .ok_or_else(|| MonarrError::Config("VOD source missing".into()))?;
    if !source.enabled {
        return Err(MonarrError::Policy("VOD source is disabled".into()));
    }

    let max_connections = usize::try_from(source.max_connections.max(1)).unwrap_or(1);
    let ep_id_opt = episode_id.map(str::trim).filter(|s| !s.is_empty());

    // M3U-backed VOD mapping with encrypted `livetv_streams` URL.
    if let (Some(stream_id), None) = (mapping.stream_id.as_deref(), ep_id_opt) {
        if let Some(stream) = engine.db().get_livetv_stream(stream_id).await? {
            if let (Some(ct), Some(nonce)) = (&stream.url_ciphertext, &stream.url_nonce) {
                let secret = decrypt_livetv_stream_url(engine.vault(), &stream.id, ct, nonce)?;
                let url_str = monarr_core::SecretString::expose_secret(&secret).to_string();
                let ext = sanitize_container_ext(mapping.container_ext.as_deref(), "mp4");
                let headers = match source.vault_secret_key.as_deref() {
                    Some(vk) => load_source_secret(engine.db(), engine.vault(), vk)
                        .await
                        .ok()
                        .flatten()
                        .map(|creds| creds.headers.clone())
                        .unwrap_or_default(),
                    None => HashMap::new(),
                };
                return Ok(ResolvedVodMedia {
                    title: mapping.title.clone(),
                    source_id: source.id,
                    max_connections,
                    allow_private_ip: source.allow_private_ip,
                    user_agent: source.user_agent,
                    headers,
                    upstream_url: Zeroizing::new(url_str),
                    container_ext: ext,
                    mapping,
                });
            }
        }
    }

    if !source.kind.eq_ignore_ascii_case("xtream") {
        return Err(MonarrError::Config(
            "VOD playback/download requires Xtream source credentials or encrypted stream URL"
                .into(),
        ));
    }

    let vk = source
        .vault_secret_key
        .as_deref()
        .ok_or_else(|| MonarrError::Config("source has no vaulted credentials".into()))?;
    let creds = load_source_secret(engine.db(), engine.vault(), vk)
        .await?
        .ok_or_else(|| MonarrError::Config("source vault credentials missing".into()))?;

    if mapping.vod_kind.eq_ignore_ascii_case("series") {
        let ep_id = ep_id_opt.ok_or_else(|| {
            MonarrError::Parse(
                "series VOD playback/download requires query parameter 'episode_id'".into(),
            )
        })?;
        let info =
            fetch_xc_series_info_json(engine.http(), &source, &creds, &mapping.external_id).await?;
        let (ext, ep_title) = find_episode_metadata(&info, ep_id).ok_or_else(|| {
            MonarrError::NotFound(format!(
                "episode '{ep_id}' not found in series '{}'",
                mapping.title
            ))
        })?;
        let upstream_url = build_xc_stream_url(&creds, "series", ep_id, Some(&ext))?;
        let title = match ep_title {
            Some(t) => format!("{} - {}", mapping.title, t),
            None => format!("{} - Episode {ep_id}", mapping.title),
        };
        return Ok(ResolvedVodMedia {
            source_id: source.id,
            max_connections,
            allow_private_ip: source.allow_private_ip,
            user_agent: source.user_agent,
            headers: creds.headers.clone(),
            upstream_url,
            container_ext: ext,
            title,
            mapping,
        });
    }

    let ext = sanitize_container_ext(mapping.container_ext.as_deref(), "mp4");
    let kind = if mapping.vod_kind.eq_ignore_ascii_case("episode") {
        "series"
    } else {
        "movie"
    };
    let upstream_url = build_xc_stream_url(&creds, kind, &mapping.external_id, Some(&ext))?;
    Ok(ResolvedVodMedia {
        title: mapping.title.clone(),
        source_id: source.id,
        max_connections,
        allow_private_ip: source.allow_private_ip,
        user_agent: source.user_agent,
        headers: creds.headers.clone(),
        upstream_url,
        container_ext: ext,
        mapping,
    })
}

async fn open_vod_watch_stream(
    engine: &LiveTvEngine,
    resolved: ResolvedVodMedia,
    mode: &str,
    range_hdr: Option<String>,
) -> Response {
    let direct_mp4 =
        mode == "remux" && matches!(resolved.container_ext.as_str(), "mp4" | "m4v" | "mov");

    let (transcode_permit, remux_permit) = if mode == "transcode" {
        if engine.memory().pressure_level() != MemoryPressureLevel::Normal {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                "blocking transcode playback under Soft/Hard memory pressure",
            )
                .into_response();
        }
        match engine.admission().acquire_ffmpeg().await {
            Ok(p) => (Some(p), None),
            Err(e) => return map_error_response(e),
        }
    } else if !direct_mp4 {
        if engine.memory().pressure_level() == MemoryPressureLevel::Hard {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                "blocking remux playback under Hard memory pressure",
            )
                .into_response();
        }
        match std::sync::Arc::clone(&WEB_REMUX_SEM).try_acquire_owned() {
            Ok(p) => (None, Some(p)),
            Err(_) => {
                return (
                    StatusCode::TOO_MANY_REQUESTS,
                    "web remux slots saturated; retry shortly",
                )
                    .into_response()
            }
        }
    } else {
        (None, None)
    };

    let guard = match engine
        .hub()
        .acquire_passthrough_guard(
            &resolved.source_id,
            resolved.max_connections,
            &format!("vod:{}:{}", resolved.mapping.vod_kind, resolved.mapping.id),
            &resolved.title,
            ClientConnectMeta {
                token_id: None,
                client_name: "monarr-web-vod".into(),
                client_ip: "127.0.0.1".into(),
                protocol: "web-vod".into(),
                max_concurrent_streams: 8,
                is_admin: true,
                requested_session_id: None,
                owner_key: Some("web-admin".into()),
                priority: 0,
            },
        )
        .await
    {
        Ok(g) => g,
        Err(e) => return map_error_response(e),
    };

    let policy = if resolved.allow_private_ip {
        IpScopePolicy::AllowPrivateButBlockMetadata
    } else {
        IpScopePolicy::PublicOnly
    };
    let ua = resolved.user_agent.clone();
    let headers = resolved.headers.clone();
    let forwarded_range = if direct_mp4 { range_hdr.clone() } else { None };
    let resp = match send_with_ssrf_redirects_with_policy(
        engine.http(),
        reqwest::Method::GET,
        resolved.upstream_url.as_str(),
        policy,
        true,
        MAX_SSRF_REDIRECT_HOPS,
        move |rb, same_origin| {
            let mut rb = add_source_headers(rb, ua.as_deref(), &headers, same_origin);
            if let Some(ref r) = forwarded_range {
                rb = rb.header(reqwest::header::RANGE, r.as_str());
            }
            rb
        },
    )
    .await
    {
        Ok(r) => r,
        Err(e) => return map_error_response(e),
    };

    if !resp.status().is_success() && resp.status() != reqwest::StatusCode::PARTIAL_CONTENT {
        return (
            StatusCode::BAD_GATEWAY,
            format!("upstream VOD returned HTTP {}", resp.status().as_u16()),
        )
            .into_response();
    }

    if direct_mp4 {
        let status = StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::OK);
        let content_range = resp
            .headers()
            .get(reqwest::header::CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let content_len = resp
            .headers()
            .get(reqwest::header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let accept_ranges = resp
            .headers()
            .get(reqwest::header::ACCEPT_RANGES)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);

        let stream = passthrough_byte_stream(resp, guard);
        let mut out = Response::new(Body::from_stream(stream));
        *out.status_mut() = status;
        set_fmp4_stream_headers(out.headers_mut());
        if let Some(cr) = content_range {
            if let Ok(hv) = HeaderValue::from_str(&cr) {
                out.headers_mut().insert(header::CONTENT_RANGE, hv);
            }
        }
        if let Some(cl) = content_len {
            if let Ok(hv) = HeaderValue::from_str(&cl) {
                out.headers_mut().insert(header::CONTENT_LENGTH, hv);
            }
        }
        if let Some(ar) = accept_ranges {
            if let Ok(hv) = HeaderValue::from_str(&ar) {
                out.headers_mut().insert(header::ACCEPT_RANGES, hv);
            }
        }
        return out;
    }

    if mode == "remux" && matches!(resolved.container_ext.as_str(), "ts" | "mpegts") {
        return web_transport_response(
            &engine.config().ffmpeg_bin,
            Box::pin(passthrough_byte_stream(resp, guard)),
            remux_permit,
            true,
        )
        .await;
    }

    let hw_accel = parse_hwaccel_override(None, engine.config().hw_accel);
    let args = build_live_fmp4_args("pipe:0", mode, hw_accel);
    spawn_ffmpeg_fmp4_response(
        &engine.config().ffmpeg_bin,
        &args,
        transcode_permit,
        remux_permit,
        Fmp4PipeSource::VodResponse(Box::new((resp, guard))),
    )
    .await
}

async fn open_vod_download_response(
    engine: &LiveTvEngine,
    resolved: ResolvedVodMedia,
    filename: String,
) -> Response {
    let guard = match engine
        .hub()
        .acquire_passthrough_guard(
            &resolved.source_id,
            resolved.max_connections,
            &format!("vod-dl:{}", resolved.mapping.id),
            &resolved.title,
            ClientConnectMeta {
                token_id: None,
                client_name: "monarr-web-download".into(),
                client_ip: "127.0.0.1".into(),
                protocol: "web-download".into(),
                max_concurrent_streams: 8,
                is_admin: true,
                requested_session_id: None,
                owner_key: Some("web-admin".into()),
                priority: 0,
            },
        )
        .await
    {
        Ok(g) => g,
        Err(e) => return map_error_response(e),
    };

    let policy = if resolved.allow_private_ip {
        IpScopePolicy::AllowPrivateButBlockMetadata
    } else {
        IpScopePolicy::PublicOnly
    };
    let ua = resolved.user_agent.clone();
    let headers = resolved.headers.clone();
    let resp = match send_with_ssrf_redirects_with_policy(
        engine.http(),
        reqwest::Method::GET,
        resolved.upstream_url.as_str(),
        policy,
        true,
        MAX_SSRF_REDIRECT_HOPS,
        move |rb, same_origin| add_source_headers(rb, ua.as_deref(), &headers, same_origin),
    )
    .await
    {
        Ok(r) => r,
        Err(e) => return map_error_response(e),
    };

    if !resp.status().is_success() {
        return (
            StatusCode::BAD_GATEWAY,
            format!("upstream VOD returned HTTP {}", resp.status().as_u16()),
        )
            .into_response();
    }

    let content_len = resp
        .headers()
        .get(reqwest::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let stream = passthrough_byte_stream(resp, guard);
    let mut out = Response::new(Body::from_stream(stream));
    *out.status_mut() = StatusCode::OK;
    set_download_headers(out.headers_mut(), &filename, content_len.as_deref());
    out
}

fn passthrough_byte_stream(
    resp: reqwest::Response,
    guard: PassthroughGuard,
) -> impl Stream<Item = std::result::Result<Bytes, std::io::Error>> + Send {
    futures::stream::unfold((resp, guard), |(mut r, g)| async move {
        let kick = g.kick_token();
        tokio::select! {
            biased;
            _ = kick.cancelled() => None,
            chunk = tokio::time::timeout(Duration::from_secs(30), r.chunk()) => match chunk {
                Ok(Ok(Some(bytes))) => {
                    g.record_bytes(bytes.len() as u64);
                    Some((Ok::<_, std::io::Error>(bytes), (r, g)))
                }
                _ => None,
            }
        }
    })
}

fn sanitize_range_header(val: Option<&HeaderValue>) -> Option<String> {
    let raw = val?.to_str().ok()?.trim();
    if !raw.starts_with("bytes=") || raw.len() > 64 {
        return None;
    }
    let spec = &raw["bytes=".len()..];
    if spec.is_empty()
        || !spec
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'-' | b',' | b' '))
    {
        return None;
    }
    Some(raw.to_string())
}

pub fn sanitize_download_filename(title: &str, ext: &str) -> String {
    let clean_base: String = title
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, ' ' | '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect::<String>()
        .replace("..", "__");
    let trimmed = clean_base.trim_matches(|c| c == '.' || c == ' ');
    let base: String = if trimmed.is_empty() {
        "video".into()
    } else {
        trimmed.chars().take(120).collect()
    };
    let clean_ext: String = ext
        .trim()
        .trim_start_matches('.')
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(10)
        .collect();
    if clean_ext.is_empty() {
        format!("{base}.mp4")
    } else {
        format!("{base}.{clean_ext}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn episode_metadata_handles_object_and_array_seasons() {
        let obj = json!({
            "episodes": {
                "1": [
                    { "id": 1001, "title": "Pilot", "container_extension": "mkv" },
                    { "id": "1002", "title": "Second", "container_extension": "mp4" }
                ]
            }
        });
        assert_eq!(
            find_episode_metadata(&obj, "1001"),
            Some(("mkv".into(), Some("Pilot".into())))
        );
        assert_eq!(
            find_episode_metadata(&obj, "1002"),
            Some(("mp4".into(), Some("Second".into())))
        );
        assert_eq!(find_episode_metadata(&obj, "9999"), None);

        let arr = json!({
            "episodes": [
                { "id": "55", "title": "Flat", "container_extension": "mp4" }
            ]
        });
        assert_eq!(
            find_episode_metadata(&arr, "55"),
            Some(("mp4".into(), Some("Flat".into())))
        );
    }

    #[test]
    fn download_filename_and_range_sanitize_rejects_injection() {
        assert_eq!(
            sanitize_download_filename("../../evil\r\nname", "mkv;rm"),
            "______evil__name.mkvrm"
        );
        assert_eq!(sanitize_range_header(None), None);
        assert_eq!(
            sanitize_range_header(Some(&HeaderValue::from_static("bytes=0-1023"))),
            Some("bytes=0-1023".into())
        );
        assert_eq!(
            sanitize_range_header(Some(&HeaderValue::from_static("bytes=0-1;x=y"))),
            None
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn high_sys_7_web_fmp4_returns_502_on_startup_failure_and_releases_permit_on_idle_timeout(
    ) {
        use axum::body::to_bytes;
        use monarr_kernel::{ContainerMemoryBudget, SharedAdmissionController, MIB};
        use std::os::unix::fs::PermissionsExt;

        // 256 MiB budget allocates exactly 1 ffmpeg permit slot, making permit release directly falsifiable.
        let budget = ContainerMemoryBudget::from_cgroup_limit(Some(256 * MIB));
        let admission = SharedAdmissionController::new(&budget);
        let dir = tempfile::tempdir().unwrap();

        // Case A: ffmpeg exits 1 with 0 stdout bytes and URL-containing stderr -> 502 Bad Gateway (not 200 OK!)
        // with redacted error body and immediate AdmissionPermit release.
        let fail_bin = dir.path().join("ffmpeg_fail.sh");
        std::fs::write(
            &fail_bin,
            "#!/bin/sh\necho 'https://iptv.example/live/alice/s3cr3tPass/42.ts: Invalid data found' >&2\nexit 1\n",
        )
        .unwrap();
        std::fs::set_permissions(&fail_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let permit_a = admission.acquire_ffmpeg().await.unwrap();
        let resp_a = spawn_ffmpeg_fmp4_response_with_timeouts(
            fail_bin.to_str().unwrap(),
            &[],
            Some(permit_a),
            None,
            Fmp4PipeSource::Empty,
            Duration::from_secs(2),
            Duration::from_millis(200),
        )
        .await;
        assert_eq!(resp_a.status(), StatusCode::BAD_GATEWAY);
        let body_a = to_bytes(resp_a.into_body(), 8192).await.unwrap();
        let text_a = String::from_utf8_lossy(&body_a);
        assert!(text_a.contains("Invalid data found"), "got: {text_a}");
        assert!(
            !text_a.contains("s3cr3tPass"),
            "stderr reason must redact embedded stream URL credentials: {text_a}"
        );

        // Permit A must already be released so we can immediately re-acquire the single slot.
        let permit_b = tokio::time::timeout(Duration::from_millis(250), admission.acquire_ffmpeg())
            .await
            .expect("AdmissionPermit must be released immediately on 502 startup failure")
            .unwrap();

        // Case B: ffmpeg writes initial fMP4 header bytes then hangs silent -> returns 200 OK,
        // yields first chunk, then kills wedged child after idle timeout and releases AdmissionPermit!
        let wedge_bin = dir.path().join("ffmpeg_wedge.sh");
        std::fs::write(
            &wedge_bin,
            "#!/bin/sh\nprintf 'ftypisom-init-segment'\nsleep 60\n",
        )
        .unwrap();
        std::fs::set_permissions(&wedge_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let resp_b = spawn_ffmpeg_fmp4_response_with_timeouts(
            wedge_bin.to_str().unwrap(),
            &[],
            Some(permit_b),
            None,
            Fmp4PipeSource::Empty,
            Duration::from_secs(2),
            Duration::from_millis(200),
        )
        .await;
        assert_eq!(resp_b.status(), StatusCode::OK);
        let body_b = tokio::time::timeout(
            Duration::from_secs(3),
            to_bytes(resp_b.into_body(), 64 * 1024),
        )
        .await
        .expect("idle timeout must terminate wedged ffmpeg stream")
        .unwrap();
        assert_eq!(&body_b[..], b"ftypisom-init-segment");

        let _reacquired =
            tokio::time::timeout(Duration::from_millis(250), admission.acquire_ffmpeg())
                .await
                .expect("AdmissionPermit must be released after idle-timeout stream termination")
                .unwrap();
    }
}
