use crate::ingest::load_source_secret;
use crate::ingest::xtream::build_xc_stream_url;
use crate::proxy::hls_follower::{follow_hls_playlist, HlsFollowError};
use crate::proxy::live_hls::LiveHlsDir;
use crate::proxy::ts_sync::{TsSyncFramer, TS_CHUNK_TARGET_BYTES};
use bytes::Bytes;
use monarr_core::{LiveTvModuleConfig, MonarrError, Result, SecretVault};
use monarr_db::livetv::{
    decrypt_livetv_stream_url, LiveTvSourceRow, LiveTvStreamProfileRow, LiveTvStreamRow,
};
use monarr_db::Database;
use monarr_kernel::{
    build_live_remux_args, build_live_transcode_hls_args, build_live_transcode_ts_args,
    parse_hwaccel_override, redact_ffmpeg_argv, send_with_ssrf_redirects, validate_http_url,
    HttpClientPool, MemoryPressureLevel, MemoryPressureMonitor, SharedAdmissionController,
    MAX_SSRF_REDIRECT_HOPS,
};
use reqwest::Method;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};
use zeroize::Zeroizing;

/// Resolved dial target for an upstream stream (always wrapped in `Zeroizing<String>`).
pub struct ResolvedUpstream {
    pub dial_url: Zeroizing<String>,
    pub allow_private: bool,
    pub user_agent: Option<String>,
}

/// Resolve the dial URL for a stream without ever persisting plaintext secrets in SQLite:
/// - Xtream sources (`url_ciphertext == None`): transiently assemble from `secrets_vault`.
/// - M3U/Custom sources: decrypt AES-256-GCM ciphertext verified by stream ID AAD.
pub async fn resolve_stream_upstream(
    db: &Database,
    vault: &SecretVault,
    source: &LiveTvSourceRow,
    stream: &LiveTvStreamRow,
    profile: &LiveTvStreamProfileRow,
) -> Result<ResolvedUpstream> {
    let dial_url = if source.kind.eq_ignore_ascii_case("xtream") || stream.url_ciphertext.is_none()
    {
        let vk = source.vault_secret_key.as_deref().ok_or_else(|| {
            MonarrError::Config(format!(
                "source '{}' missing vault_secret_key for stream '{}'",
                source.id, stream.id
            ))
        })?;
        let creds = load_source_secret(db, vault, vk).await?.ok_or_else(|| {
            MonarrError::Config(format!(
                "vault secret '{vk}' missing for source '{}'",
                source.id
            ))
        })?;
        build_xc_stream_url(
            &creds,
            &stream.stream_kind,
            &stream.external_id,
            stream.container_ext.as_deref(),
        )?
    } else {
        let ct = stream.url_ciphertext.as_deref().ok_or_else(|| {
            MonarrError::Config(format!("stream '{}' missing encrypted url", stream.id))
        })?;
        let nonce = stream.url_nonce.as_deref().ok_or_else(|| {
            MonarrError::Config(format!("stream '{}' missing url nonce", stream.id))
        })?;
        let secret = decrypt_livetv_stream_url(vault, &stream.id, ct, nonce)?;
        Zeroizing::new(secret.expose_secret().to_string())
    };

    // Always pre-validate SSRF policy before dialing or launching ffmpeg.
    validate_http_url(dial_url.as_str(), source.allow_private_ip)?;

    let user_agent = profile
        .user_agent_override
        .clone()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| source.user_agent.clone().filter(|s| !s.trim().is_empty()));

    Ok(ResolvedUpstream {
        dial_url,
        allow_private: source.allow_private_ip,
        user_agent,
    })
}

/// Stream from a resolved upstream using the profile's ingestion mode (`direct_ts`, `hls_to_ts`,
/// `ffmpeg_remux`, `ffmpeg_transcode`), emitting 188-byte-aligned MPEG-TS chunks + latest PAT/PMT
/// into `on_chunk`. Returns `Ok(())` on graceful cancellation, or `Err(...)` on stall/EOF/error.
#[allow(clippy::too_many_arguments)]
pub async fn pump_upstream_stream<F>(
    cfg: &LiveTvModuleConfig,
    http: &HttpClientPool,
    admission: &SharedAdmissionController,
    memory: &MemoryPressureMonitor,
    data_dir: &Path,
    channel_id: &str,
    upstream: &ResolvedUpstream,
    profile: &LiveTvStreamProfileRow,
    cancel: CancellationToken,
    mut on_chunk: F,
) -> Result<()>
where
    F: FnMut(Bytes, Option<Bytes>, Option<Bytes>) -> bool,
{
    let startup_timeout = Duration::from_secs(profile.startup_timeout_secs.clamp(2, 60) as u64);
    let read_timeout = Duration::from_secs(profile.read_timeout_secs.clamp(2, 120) as u64);
    let extra_args: Vec<String> =
        serde_json::from_str(&profile.ffmpeg_args_json).unwrap_or_default();

    let kind = profile.kind.trim().to_ascii_lowercase();
    let is_hls_url = upstream.dial_url.to_ascii_lowercase().contains(".m3u8");

    match kind.as_str() {
        "direct_ts" => {
            if is_hls_url {
                pump_hls_with_escalation(
                    cfg,
                    http,
                    upstream,
                    &extra_args,
                    startup_timeout,
                    read_timeout,
                    cancel,
                    &mut on_chunk,
                )
                .await
            } else {
                pump_direct_ts(
                    cfg,
                    http,
                    upstream,
                    &extra_args,
                    startup_timeout,
                    read_timeout,
                    cancel,
                    &mut on_chunk,
                )
                .await
            }
        }
        "hls_to_ts" => {
            pump_hls_with_escalation(
                cfg,
                http,
                upstream,
                &extra_args,
                startup_timeout,
                read_timeout,
                cancel,
                &mut on_chunk,
            )
            .await
        }
        "ffmpeg_remux" => {
            pump_ffmpeg_remux(
                cfg,
                upstream,
                &extra_args,
                startup_timeout,
                read_timeout,
                cancel,
                &mut on_chunk,
            )
            .await
        }
        "ffmpeg_transcode" => {
            if memory.pressure_level() != MemoryPressureLevel::Normal {
                return Err(MonarrError::Policy(
                    "blocking ffmpeg_transcode under Soft/Hard memory pressure".into(),
                ));
            }
            let _permit = admission.acquire_ffmpeg().await?;
            let hw_accel =
                parse_hwaccel_override(profile.hw_accel_override.as_deref(), cfg.hw_accel);
            if profile.output_format.eq_ignore_ascii_case("hls") {
                pump_ffmpeg_transcode_hls(
                    cfg,
                    data_dir,
                    channel_id,
                    upstream,
                    hw_accel,
                    &profile.audio_codec,
                    &extra_args,
                    cancel,
                )
                .await
            } else {
                pump_ffmpeg_transcode_ts(
                    cfg,
                    upstream,
                    hw_accel,
                    &profile.audio_codec,
                    &extra_args,
                    startup_timeout,
                    read_timeout,
                    cancel,
                    &mut on_chunk,
                )
                .await
            }
        }
        "redirect" => Err(MonarrError::Policy(
            "redirect profile must be handled directly at HTTP layer".into(),
        )),
        other => Err(MonarrError::Parse(format!(
            "unsupported stream profile kind '{other}'"
        ))),
    }
}

#[allow(clippy::too_many_arguments)]
async fn pump_direct_ts<F>(
    cfg: &LiveTvModuleConfig,
    http: &HttpClientPool,
    upstream: &ResolvedUpstream,
    extra_args: &[String],
    startup_timeout: Duration,
    read_timeout: Duration,
    cancel: CancellationToken,
    on_chunk: &mut F,
) -> Result<()>
where
    F: FnMut(Bytes, Option<Bytes>, Option<Bytes>) -> bool,
{
    let ua = upstream.user_agent.clone();
    let mut resp = tokio::time::timeout(
        startup_timeout,
        send_with_ssrf_redirects(
            http,
            Method::GET,
            upstream.dial_url.as_str(),
            upstream.allow_private,
            true,
            MAX_SSRF_REDIRECT_HOPS,
            move |mut rb, _| {
                if let Some(ref u) = ua {
                    rb = rb.header(reqwest::header::USER_AGENT, u.as_str());
                }
                rb
            },
        ),
    )
    .await
    .map_err(|_| MonarrError::Network("upstream connect timed out".into()))??;

    if !resp.status().is_success() {
        return Err(MonarrError::Network(format!(
            "upstream stream returned HTTP {}",
            resp.status().as_u16()
        )));
    }

    // If upstream responded with an HLS playlist despite a non-.m3u8 URL, transparently switch to hls_to_ts.
    let ct = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    if ct.contains("mpegurl") {
        drop(resp);
        return pump_hls_with_escalation(
            cfg,
            http,
            upstream,
            extra_args,
            startup_timeout,
            read_timeout,
            cancel,
            on_chunk,
        )
        .await;
    }

    let mut framer = TsSyncFramer::new();
    let mut first_chunk = true;
    loop {
        let timeout = if first_chunk {
            startup_timeout
        } else {
            read_timeout
        };
        tokio::select! {
            _ = cancel.cancelled() => return Ok(()),
            res = tokio::time::timeout(timeout, resp.chunk()) => {
                match res {
                    Ok(Ok(Some(raw))) => {
                        if first_chunk && raw.starts_with(b"#EXTM3U") {
                            drop(resp);
                            return pump_hls_with_escalation(
                                cfg,
                                http,
                                upstream,
                                extra_args,
                                startup_timeout,
                                read_timeout,
                                cancel,
                                on_chunk,
                            ).await;
                        }
                        first_chunk = false;
                        for aligned in framer.push(&raw) {
                            if !on_chunk(aligned, framer.latest_pat().cloned(), framer.latest_pmt().cloned()) {
                                return Ok(());
                            }
                        }
                    }
                    Ok(Ok(None)) => {
                        if let Some(rem) = framer.flush() {
                            let _ = on_chunk(rem, framer.latest_pat().cloned(), framer.latest_pmt().cloned());
                        }
                        return Err(MonarrError::Network("upstream stream closed (EOF)".into()));
                    }
                    Ok(Err(e)) => {
                        return Err(MonarrError::Network(format!("upstream stream read error: {e}")));
                    }
                    Err(_) => {
                        return Err(MonarrError::Network("upstream stream read timed out (stalled)".into()));
                    }
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn pump_hls_with_escalation<F>(
    cfg: &LiveTvModuleConfig,
    http: &HttpClientPool,
    upstream: &ResolvedUpstream,
    extra_args: &[String],
    startup_timeout: Duration,
    read_timeout: Duration,
    cancel: CancellationToken,
    on_chunk: &mut F,
) -> Result<()>
where
    F: FnMut(Bytes, Option<Bytes>, Option<Bytes>) -> bool,
{
    let mut framer = TsSyncFramer::new();
    let res = follow_hls_playlist(
        http,
        upstream.dial_url.as_str(),
        upstream.allow_private,
        upstream.user_agent.as_deref(),
        startup_timeout,
        read_timeout,
        cancel.clone(),
        |raw| {
            for aligned in framer.push(&raw) {
                if !on_chunk(
                    aligned,
                    framer.latest_pat().cloned(),
                    framer.latest_pmt().cloned(),
                ) {
                    return false;
                }
            }
            true
        },
    )
    .await;

    match res {
        Ok(()) => Ok(()),
        Err(HlsFollowError::EscalationRequired(reason)) => {
            warn!(reason = %reason, "HLS follower escalating to ffmpeg_remux");
            pump_ffmpeg_remux(
                cfg,
                upstream,
                extra_args,
                startup_timeout,
                read_timeout,
                cancel,
                on_chunk,
            )
            .await
        }
        Err(HlsFollowError::StreamError(e)) => Err(e),
    }
}

#[allow(clippy::too_many_arguments)]
async fn pump_ffmpeg_remux<F>(
    cfg: &LiveTvModuleConfig,
    upstream: &ResolvedUpstream,
    extra_args: &[String],
    startup_timeout: Duration,
    read_timeout: Duration,
    cancel: CancellationToken,
    on_chunk: &mut F,
) -> Result<()>
where
    F: FnMut(Bytes, Option<Bytes>, Option<Bytes>) -> bool,
{
    let args = build_live_remux_args(
        upstream.dial_url.as_str(),
        upstream.user_agent.as_deref(),
        extra_args,
    );
    pump_ffmpeg_stdout(
        &cfg.ffmpeg_bin,
        &args,
        startup_timeout,
        read_timeout,
        cancel,
        on_chunk,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn pump_ffmpeg_transcode_ts<F>(
    cfg: &LiveTvModuleConfig,
    upstream: &ResolvedUpstream,
    hw_accel: monarr_core::HwAccelMode,
    audio_codec: &str,
    extra_args: &[String],
    startup_timeout: Duration,
    read_timeout: Duration,
    cancel: CancellationToken,
    on_chunk: &mut F,
) -> Result<()>
where
    F: FnMut(Bytes, Option<Bytes>, Option<Bytes>) -> bool,
{
    let args = build_live_transcode_ts_args(
        upstream.dial_url.as_str(),
        hw_accel,
        audio_codec,
        upstream.user_agent.as_deref(),
        extra_args,
    );
    pump_ffmpeg_stdout(
        &cfg.ffmpeg_bin,
        &args,
        startup_timeout,
        read_timeout,
        cancel,
        on_chunk,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn pump_ffmpeg_transcode_hls(
    cfg: &LiveTvModuleConfig,
    data_dir: &Path,
    channel_id: &str,
    upstream: &ResolvedUpstream,
    hw_accel: monarr_core::HwAccelMode,
    audio_codec: &str,
    extra_args: &[String],
    cancel: CancellationToken,
) -> Result<()> {
    let hls_dir = LiveHlsDir::create(data_dir, channel_id)?;
    let out_m3u8 = hls_dir.playlist_path();
    let args = build_live_transcode_hls_args(
        upstream.dial_url.as_str(),
        &out_m3u8,
        hw_accel,
        audio_codec,
        upstream.user_agent.as_deref(),
        extra_args,
    );
    debug!(
        bin = %cfg.ffmpeg_bin,
        argv = ?redact_ffmpeg_argv(&args),
        "spawning live HLS ffmpeg transcode"
    );

    let mut child = Command::new(&cfg.ffmpeg_bin)
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| MonarrError::Internal(format!("spawn ffmpeg failed: {e}")))?;

    let mut quota_tick = tokio::time::interval(Duration::from_secs(5));
    loop {
        tokio::select! {
            _ = cancel.cancelled() => {
                let _ = child.kill().await;
                return Ok(());
            }
            _ = quota_tick.tick() => {
                let _ = hls_dir.enforce_quota();
            }
            status = child.wait() => {
                return match status {
                    Ok(st) if st.success() => Err(MonarrError::Network("ffmpeg HLS exited (EOF)".into())),
                    Ok(st) => Err(MonarrError::Network(format!("ffmpeg HLS exited with {st}"))),
                    Err(e) => Err(MonarrError::Network(format!("ffmpeg HLS wait error: {e}"))),
                };
            }
        }
    }
}

async fn pump_ffmpeg_stdout<F>(
    ffmpeg_bin: &str,
    args: &[String],
    startup_timeout: Duration,
    read_timeout: Duration,
    cancel: CancellationToken,
    on_chunk: &mut F,
) -> Result<()>
where
    F: FnMut(Bytes, Option<Bytes>, Option<Bytes>) -> bool,
{
    debug!(
        bin = %ffmpeg_bin,
        argv = ?redact_ffmpeg_argv(args),
        "spawning live ffmpeg pipeline"
    );

    let mut child = Command::new(ffmpeg_bin)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| MonarrError::Internal(format!("spawn ffmpeg failed: {e}")))?;

    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| MonarrError::Internal("ffmpeg stdout pipe missing".into()))?;

    let mut framer = TsSyncFramer::new();
    let mut buf = vec![0u8; TS_CHUNK_TARGET_BYTES];
    let mut first = true;

    loop {
        let timeout = if first { startup_timeout } else { read_timeout };
        tokio::select! {
            _ = cancel.cancelled() => {
                let _ = child.kill().await;
                return Ok(());
            }
            res = tokio::time::timeout(timeout, stdout.read(&mut buf)) => {
                match res {
                    Ok(Ok(0)) => {
                        if let Some(rem) = framer.flush() {
                            let _ = on_chunk(rem, framer.latest_pat().cloned(), framer.latest_pmt().cloned());
                        }
                        return Err(MonarrError::Network("ffmpeg pipe reached EOF".into()));
                    }
                    Ok(Ok(n)) => {
                        first = false;
                        for aligned in framer.push(&buf[..n]) {
                            if !on_chunk(aligned, framer.latest_pat().cloned(), framer.latest_pmt().cloned()) {
                                let _ = child.kill().await;
                                return Ok(());
                            }
                        }
                    }
                    Ok(Err(e)) => {
                        let _ = child.kill().await;
                        return Err(MonarrError::Network(format!("ffmpeg stdout read error: {e}")));
                    }
                    Err(_) => {
                        let _ = child.kill().await;
                        return Err(MonarrError::Network("ffmpeg stdout read timed out".into()));
                    }
                }
            }
        }
    }
}
