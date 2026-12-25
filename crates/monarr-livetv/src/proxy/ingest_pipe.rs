use crate::ingest::load_source_secret;
use crate::ingest::xtream::build_xc_stream_url;
use crate::proxy::hls_follower::{follow_hls_playlist, HlsFollowError};
use crate::proxy::live_hls::{
    enforce_hls_dir_quota, sample_hls_dir_sizes, LiveHlsDir, MAX_CHANNEL_HLS_BYTES,
};
use crate::proxy::ts_sync::{TsSyncFramer, TS_CHUNK_TARGET_BYTES};
use base64::engine::general_purpose::{STANDARD as B64_STANDARD, URL_SAFE_NO_PAD};
use base64::Engine;
use bytes::Bytes;
use monarr_core::{LiveTvModuleConfig, MonarrError, Result, SecretVault};
use monarr_db::livetv::{
    decrypt_livetv_stream_url, LiveTvSourceRow, LiveTvStreamProfileRow, LiveTvStreamRow,
};
use monarr_db::Database;
use monarr_kernel::{
    is_ip_blocked, is_restricted_hostname, parse_hwaccel_override, redact_ffmpeg_argv,
    send_with_ssrf_redirects_with_policy, try_build_live_remux_args,
    try_build_live_transcode_hls_args, try_build_live_transcode_ts_args,
    validate_http_url_with_policy, HttpClientPool, IpScopePolicy, MemoryPressureLevel,
    MemoryPressureMonitor, SharedAdmissionController, DNS_LOOKUP_TIMEOUT, MAX_SSRF_REDIRECT_HOPS,
};
use reqwest::{Method, RequestBuilder, Response};
use ring::hmac;
use ring::rand::{SecureRandom, SystemRandom};
use std::collections::HashMap;
use std::ffi::OsString;
use std::net::SocketAddr;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};
use zeroize::{Zeroize, Zeroizing};

const MAX_PROXY_HEAD_BYTES: usize = 16 * 1024;
const MAX_PROXY_CONNECTIONS: usize = 64;
const MAX_FFMPEG_STDERR_TAIL: usize = 4096;

/// Events emitted by [`pump_upstream_stream`] into `StreamHub`.
pub enum PumpEvent {
    Ts {
        chunk: Bytes,
        pat: Option<Bytes>,
        pmt: Option<Bytes>,
    },
    HlsDiskBytes(u64),
}

fn scope_policy(allow_private: bool) -> IpScopePolicy {
    if allow_private {
        IpScopePolicy::AllowPrivateButBlockMetadata
    } else {
        IpScopePolicy::PublicOnly
    }
}

/// Ephemeral `127.0.0.1:0` SSRF-validating HTTP + `CONNECT` forward proxy for `ffmpeg` HLS runs.
/// Requires a CSPRNG `Proxy-Authorization: Basic` nonce and enforces `IpScopePolicy` + 4s DNS
/// resolution + connect-time IP checks on every dial and redirect.
pub struct SsrfForwardProxy {
    addr: SocketAddr,
    nonce: Zeroizing<String>,
    expected_auth_header: Zeroizing<String>,
    cancel: CancellationToken,
}

impl Drop for SsrfForwardProxy {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl SsrfForwardProxy {
    #[cfg(test)]
    async fn start(http: HttpClientPool, allow_private: bool) -> Result<Self> {
        Self::start_with(http, allow_private, None).await
    }

    async fn start_for(http: HttpClientPool, upstream: &ResolvedUpstream) -> Result<Self> {
        let source = ProxySourceHeaders::of(upstream).map(Arc::new);
        Self::start_with(http, upstream.allow_private, source).await
    }

    async fn start_with(
        http: HttpClientPool,
        allow_private: bool,
        source: Option<Arc<ProxySourceHeaders>>,
    ) -> Result<Self> {
        let mut raw_nonce = [0u8; 24];
        let mut mac_key_bytes = [0u8; 32];
        let rng = SystemRandom::new();
        rng.fill(&mut raw_nonce).map_err(|_| {
            MonarrError::Internal("CSPRNG failed generating ffmpeg SSRF proxy nonce".into())
        })?;
        rng.fill(&mut mac_key_bytes).map_err(|_| {
            MonarrError::Internal("CSPRNG failed generating ffmpeg SSRF proxy HMAC key".into())
        })?;
        let nonce = Zeroizing::new(URL_SAFE_NO_PAD.encode(raw_nonce));
        let userpass = Zeroizing::new(format!("monarr:{}", nonce.as_str()));
        let expected_auth_header = Zeroizing::new(format!(
            "Basic {}",
            B64_STANDARD.encode(userpass.as_bytes())
        ));
        let auth_hmac_key = Arc::new(hmac::Key::new(hmac::HMAC_SHA256, &mac_key_bytes));
        let expected_auth_tag: Arc<Vec<u8>> = Arc::new(
            hmac::sign(&auth_hmac_key, expected_auth_header.as_bytes())
                .as_ref()
                .to_vec(),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.map_err(|e| {
            MonarrError::Network(format!("bind ephemeral ffmpeg SSRF proxy failed: {e}"))
        })?;
        let addr = listener.local_addr().map_err(|e| {
            MonarrError::Network(format!("inspect ephemeral ffmpeg SSRF proxy addr: {e}"))
        })?;
        let cancel = CancellationToken::new();
        let cancel_loop = cancel.clone();
        let policy = scope_policy(allow_private);
        let conn_sem = Arc::new(Semaphore::new(MAX_PROXY_CONNECTIONS));

        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = cancel_loop.cancelled() => break,
                    accepted = listener.accept() => {
                        let Ok((sock, _)) = accepted else {
                            break;
                        };
                        let Ok(permit) = Arc::clone(&conn_sem).try_acquire_owned() else {
                            drop(sock);
                            continue;
                        };
                        let http_c = http.clone();
                        let source_c = source.clone();
                        let conn_cancel = cancel_loop.child_token();
                        let key_c = Arc::clone(&auth_hmac_key);
                        let tag_c = Arc::clone(&expected_auth_tag);
                        tokio::spawn(async move {
                            let _permit = permit;
                            let _ = handle_proxy_client(sock, http_c, policy, source_c, &key_c, &tag_c, conn_cancel).await;
                        });
                    }
                }
            }
        });

        Ok(Self {
            addr,
            nonce,
            expected_auth_header,
            cancel,
        })
    }

    pub fn proxy_url(&self) -> String {
        format!(
            "http://monarr:{}@127.0.0.1:{}",
            self.nonce.as_str(),
            self.addr.port()
        )
    }

    pub fn listen_addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn proxy_auth_header(&self) -> &str {
        self.expected_auth_header.as_str()
    }
}

async fn handle_proxy_client(
    mut client: TcpStream,
    http: HttpClientPool,
    policy: IpScopePolicy,
    source: Option<Arc<ProxySourceHeaders>>,
    auth_hmac_key: &hmac::Key,
    expected_auth_tag: &[u8],
    cancel: CancellationToken,
) -> Result<()> {
    let mut head = Vec::with_capacity(1024);
    let mut tmp = [0u8; 1024];
    let header_end = loop {
        let n = tokio::select! {
            _ = cancel.cancelled() => return Ok(()),
            res = tokio::time::timeout(Duration::from_secs(5), client.read(&mut tmp)) => {
                match res {
                    Ok(Ok(0)) | Err(_) => return Ok(()),
                    Ok(Ok(n)) => n,
                    Ok(Err(_)) => return Ok(()),
                }
            }
        };
        if head.len().saturating_add(n) > MAX_PROXY_HEAD_BYTES {
            let _ = write_proxy_err(&mut client, 431, "Request Header Fields Too Large").await;
            return Ok(());
        }
        head.extend_from_slice(&tmp[..n]);
        if let Some(pos) = head.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
    };

    let leftover = head[header_end + 4..].to_vec();
    let head_str = String::from_utf8_lossy(&head[..header_end]);
    let mut lines = head_str.split("\r\n");
    let Some(req_line) = lines.next() else {
        let _ = write_proxy_err(&mut client, 400, "Bad Request").await;
        return Ok(());
    };
    let mut parts = req_line.split_whitespace();
    let (Some(method), Some(target), Some(_version)) = (parts.next(), parts.next(), parts.next())
    else {
        let _ = write_proxy_err(&mut client, 400, "Bad Request").await;
        return Ok(());
    };

    let mut req_headers: Vec<(String, String)> = Vec::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            req_headers.push((k.trim().to_string(), v.trim().to_string()));
        }
    }

    let authed = req_headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("proxy-authorization"))
        .is_some_and(|(_, v)| hmac::verify(auth_hmac_key, v.as_bytes(), expected_auth_tag).is_ok());
    if !authed {
        let _ = client
            .write_all(
                b"HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm=\"monarr-ssrf-proxy\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .await;
        return Ok(());
    }

    if method.eq_ignore_ascii_case("CONNECT") {
        let (host, port) = match parse_connect_authority(target) {
            Ok(hp) => hp,
            Err(msg) => {
                let _ = write_proxy_err(&mut client, 403, &msg.to_string()).await;
                return Ok(());
            }
        };
        let check_url = format!("https://{target}");
        if let Err(e) = validate_http_url_with_policy(&check_url, policy) {
            let _ = write_proxy_err(&mut client, 403, &e.to_string()).await;
            return Ok(());
        }
        let addrs = match resolve_validated_socket_addrs(&host, port, policy).await {
            Ok(a) => a,
            Err(e) => {
                let _ = write_proxy_err(&mut client, 403, &e.to_string()).await;
                return Ok(());
            }
        };
        let mut upstream =
            match tokio::time::timeout(Duration::from_secs(10), TcpStream::connect(&addrs[..]))
                .await
            {
                Ok(Ok(s)) => s,
                _ => {
                    let _ = write_proxy_err(&mut client, 502, "Bad Gateway").await;
                    return Ok(());
                }
            };
        if client
            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .await
            .is_err()
        {
            return Ok(());
        }
        if !leftover.is_empty() && upstream.write_all(&leftover).await.is_err() {
            return Ok(());
        }
        copy_bidirectional_with_idle_timeout(
            &mut client,
            &mut upstream,
            Duration::from_secs(60),
            &cancel,
        )
        .await;
        return Ok(());
    }

    let req_method = if method.eq_ignore_ascii_case("GET") {
        Method::GET
    } else if method.eq_ignore_ascii_case("HEAD") {
        Method::HEAD
    } else {
        let _ = write_proxy_err(&mut client, 405, "Method Not Allowed").await;
        return Ok(());
    };

    if let Err(e) = validate_http_url_with_policy(target, policy) {
        let _ = write_proxy_err(&mut client, 403, &e.to_string()).await;
        return Ok(());
    }

    let forwarded_headers = req_headers;
    let source = source.filter(|s| url::Url::parse(target).is_ok_and(|u| u.origin() == s.origin));
    let mut resp = match send_with_ssrf_redirects_with_policy(
        &http,
        req_method.clone(),
        target,
        policy,
        true,
        MAX_SSRF_REDIRECT_HOPS,
        move |mut rb, is_same_origin| {
            let source = source.as_deref().filter(|_| is_same_origin);
            for (k, v) in &forwarded_headers {
                if source.is_some_and(|s| s.has(k)) {
                    continue;
                }
                if k.eq_ignore_ascii_case("user-agent")
                    || k.eq_ignore_ascii_case("accept")
                    || k.eq_ignore_ascii_case("range")
                    || k.eq_ignore_ascii_case("icy-metadata")
                    || (is_same_origin
                        && (k.eq_ignore_ascii_case("authorization")
                            || k.eq_ignore_ascii_case("cookie")))
                {
                    rb = rb.header(k.as_str(), v.as_str());
                }
            }
            for (k, v) in source.iter().flat_map(|s| &s.headers) {
                rb = rb.header(k.as_str(), v.as_str());
            }
            rb
        },
    )
    .await
    {
        Ok(r) => r,
        Err(MonarrError::Policy(msg)) => {
            let _ = write_proxy_err(&mut client, 403, &msg).await;
            return Ok(());
        }
        Err(e) => {
            let _ = write_proxy_err(&mut client, 502, &e.to_string()).await;
            return Ok(());
        }
    };

    let status = resp.status();
    let reason = status.canonical_reason().unwrap_or("OK");
    let mut resp_head = format!("HTTP/1.1 {} {}\r\n", status.as_u16(), reason);
    for hname in [
        reqwest::header::CONTENT_TYPE,
        reqwest::header::CONTENT_LENGTH,
        reqwest::header::CONTENT_RANGE,
        reqwest::header::ACCEPT_RANGES,
        reqwest::header::CACHE_CONTROL,
    ] {
        if let Some(val) = resp.headers().get(&hname).and_then(|v| v.to_str().ok()) {
            let clean = val.replace(['\r', '\n'], "");
            resp_head.push_str(&format!("{}: {}\r\n", hname.as_str(), clean));
        }
    }
    resp_head.push_str("Connection: close\r\n\r\n");
    if client.write_all(resp_head.as_bytes()).await.is_err() {
        return Ok(());
    }
    if req_method == Method::HEAD {
        return Ok(());
    }
    loop {
        let next = tokio::select! {
            _ = cancel.cancelled() => break,
            c = tokio::time::timeout(Duration::from_secs(30), resp.chunk()) => c,
        };
        match next {
            Ok(Ok(Some(chunk))) => {
                if client.write_all(&chunk).await.is_err() {
                    break;
                }
            }
            Ok(Ok(None)) | Ok(Err(_)) | Err(_) => break,
        }
    }
    Ok(())
}

async fn write_proxy_err(client: &mut TcpStream, code: u16, msg: &str) -> std::io::Result<()> {
    let clean = msg.replace(['\r', '\n'], " ");
    let body = format!("{clean}\n");
    let resp = format!(
        "HTTP/1.1 {code} {clean}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    client.write_all(resp.as_bytes()).await
}

fn parse_connect_authority(target: &str) -> Result<(String, u16)> {
    let trimmed = target.trim();
    if let Some(rest) = trimmed.strip_prefix('[') {
        let Some((host, port_s)) = rest.split_once("]:") else {
            return Err(MonarrError::Parse(
                "malformed IPv6 CONNECT authority".into(),
            ));
        };
        let port = port_s
            .parse::<u16>()
            .ok()
            .filter(|p| *p > 0)
            .ok_or_else(|| MonarrError::Policy("invalid CONNECT port".into()))?;
        return Ok((host.to_string(), port));
    }
    let Some((host, port_s)) = trimmed.rsplit_once(':') else {
        return Err(MonarrError::Parse("CONNECT target missing port".into()));
    };
    if host.is_empty() || host.contains(':') {
        return Err(MonarrError::Parse("invalid CONNECT host".into()));
    }
    let port = port_s
        .parse::<u16>()
        .ok()
        .filter(|p| *p > 0)
        .ok_or_else(|| MonarrError::Policy("invalid CONNECT port".into()))?;
    Ok((host.to_string(), port))
}

async fn resolve_validated_socket_addrs(
    host: &str,
    port: u16,
    policy: IpScopePolicy,
) -> Result<Vec<SocketAddr>> {
    let clean_host = host.trim().trim_matches(['[', ']']).trim_end_matches('.');
    if is_restricted_hostname(clean_host, policy) {
        return Err(MonarrError::Policy(format!(
            "SSRF blocked restricted proxy host '{}'",
            clean_host.to_ascii_lowercase()
        )));
    }
    if let Ok(ip) = clean_host.parse::<std::net::IpAddr>() {
        if is_ip_blocked(ip, policy) {
            return Err(MonarrError::Policy(format!(
                "SSRF blocked disallowed proxy ip '{ip}'"
            )));
        }
        return Ok(vec![SocketAddr::new(ip, port)]);
    }
    let resolved: Vec<SocketAddr> = tokio::time::timeout(
        DNS_LOOKUP_TIMEOUT,
        tokio::net::lookup_host((clean_host, port)),
    )
    .await
    .map_err(|_| {
        MonarrError::Network(format!(
            "DNS resolution timed out for proxy target '{clean_host}'"
        ))
    })?
    .map_err(|e| MonarrError::Network(format!("DNS lookup failed for '{clean_host}': {e}")))?
    .collect();
    if resolved.is_empty() {
        return Err(MonarrError::Network(format!(
            "DNS lookup returned no addresses for '{clean_host}'"
        )));
    }
    for sa in &resolved {
        if is_ip_blocked(sa.ip(), policy) {
            return Err(MonarrError::Policy(format!(
                "SSRF blocked proxy DNS target '{}' -> '{}'",
                clean_host,
                sa.ip()
            )));
        }
    }
    Ok(resolved)
}

fn inject_http_proxy_arg(mut args: Vec<String>, proxy_url: &str) -> Vec<String> {
    if let Some(pos) = args.iter().position(|a| a == "-i") {
        args.splice(pos..pos, ["-http_proxy".into(), proxy_url.to_string()]);
    } else {
        args.extend(["-http_proxy".into(), proxy_url.to_string()]);
    }
    args
}

/// Add the user agent and custom headers of a source to a request for one of its streams. The
/// headers can hold credentials, so they only go to the origin of the stream URL itself: pass
/// `same_origin = false` for any other host, including one reached by a redirect.
pub(crate) fn add_source_headers(
    mut rb: RequestBuilder,
    user_agent: Option<&str>,
    headers: &HashMap<String, String>,
    same_origin: bool,
) -> RequestBuilder {
    let user_agent = user_agent.filter(|s| !s.trim().is_empty());
    if let Some(ua) = user_agent {
        rb = rb.header(reqwest::header::USER_AGENT, ua);
    }
    if same_origin {
        for (k, v) in headers {
            if user_agent.is_none() || !k.eq_ignore_ascii_case("user-agent") {
                rb = rb.header(k.as_str(), v.as_str());
            }
        }
    }
    rb
}

/// Headers the ffmpeg proxy adds to plain HTTP requests for the origin of the stream. ffmpeg does
/// not get them itself: it would send them to every host in a playlist, and its command line is
/// visible to other processes. Requests over HTTPS are tunnelled and go without them.
struct ProxySourceHeaders {
    origin: url::Origin,
    headers: HashMap<String, String>,
}

impl ProxySourceHeaders {
    fn of(upstream: &ResolvedUpstream) -> Option<Self> {
        let mut headers = upstream.headers.clone();
        if upstream.user_agent.is_some() {
            headers.retain(|k, _| !k.eq_ignore_ascii_case("user-agent"));
        }
        (!headers.is_empty()).then_some(())?;
        let origin = url::Url::parse(upstream.dial_url.as_str()).ok()?.origin();
        Some(Self { origin, headers })
    }

    fn has(&self, name: &str) -> bool {
        self.headers.keys().any(|k| k.eq_ignore_ascii_case(name))
    }
}

impl Drop for ProxySourceHeaders {
    fn drop(&mut self) {
        for v in self.headers.values_mut() {
            v.zeroize();
        }
    }
}

/// Resolved dial target for an upstream stream (always wrapped in `Zeroizing<String>`).
pub struct ResolvedUpstream {
    pub dial_url: Zeroizing<String>,
    pub allow_private: bool,
    pub user_agent: Option<String>,
    pub headers: HashMap<String, String>,
}

impl Drop for ResolvedUpstream {
    fn drop(&mut self) {
        for v in self.headers.values_mut() {
            v.zeroize();
        }
    }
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
    let mut headers = HashMap::new();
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
        headers = creds.headers.clone();
        build_xc_stream_url(
            &creds,
            &stream.stream_kind,
            &stream.external_id,
            stream.container_ext.as_deref(),
        )?
    } else {
        if let Some(vk) = source.vault_secret_key.as_deref() {
            if let Ok(Some(creds)) = load_source_secret(db, vault, vk).await {
                headers = creds.headers.clone();
            }
        }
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
    validate_http_url_with_policy(dial_url.as_str(), scope_policy(source.allow_private_ip))?;

    let user_agent = profile
        .user_agent_override
        .clone()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| source.user_agent.clone().filter(|s| !s.trim().is_empty()));

    Ok(ResolvedUpstream {
        dial_url,
        allow_private: source.allow_private_ip,
        user_agent,
        headers,
    })
}

/// Stream from a resolved upstream using the profile's ingestion mode (`direct_ts`, `hls_to_ts`,
/// `ffmpeg_remux`, `ffmpeg_transcode`), emitting [`PumpEvent`]s into `on_event`. Returns `Ok(())`
/// on graceful cancellation, or `Err(...)` on stall/EOF/error.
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
    mut on_event: F,
) -> Result<()>
where
    F: FnMut(PumpEvent) -> bool,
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
                    admission,
                    memory,
                    upstream,
                    &extra_args,
                    startup_timeout,
                    read_timeout,
                    cancel,
                    &mut on_event,
                )
                .await
            } else {
                pump_direct_ts(
                    cfg,
                    http,
                    admission,
                    memory,
                    upstream,
                    &extra_args,
                    startup_timeout,
                    read_timeout,
                    cancel,
                    &mut on_event,
                )
                .await
            }
        }
        "hls_to_ts" => {
            pump_hls_with_escalation(
                cfg,
                http,
                admission,
                memory,
                upstream,
                &extra_args,
                startup_timeout,
                read_timeout,
                cancel,
                &mut on_event,
            )
            .await
        }
        "ffmpeg_remux" => {
            pump_ffmpeg_remux(
                cfg,
                http,
                admission,
                memory,
                upstream,
                &extra_args,
                startup_timeout,
                read_timeout,
                is_hls_url,
                cancel,
                &mut on_event,
            )
            .await
        }
        "ffmpeg_transcode" => {
            if memory.pressure_level() != MemoryPressureLevel::Normal {
                return Err(MonarrError::Policy(
                    "blocking ffmpeg_transcode under Soft/Hard memory pressure".into(),
                ));
            }
            let _permit = tokio::select! {
                _ = cancel.cancelled() => return Ok(()),
                res = admission.acquire_ffmpeg() => res?,
            };
            let hw_accel =
                parse_hwaccel_override(profile.hw_accel_override.as_deref(), cfg.hw_accel);
            if profile.output_format.eq_ignore_ascii_case("hls") {
                pump_ffmpeg_transcode_hls(
                    cfg,
                    http,
                    data_dir,
                    channel_id,
                    &profile.id,
                    upstream,
                    hw_accel,
                    &profile.audio_codec,
                    &extra_args,
                    startup_timeout,
                    read_timeout,
                    cancel,
                    &mut on_event,
                )
                .await
            } else {
                pump_ffmpeg_transcode_ts(
                    cfg,
                    http,
                    upstream,
                    hw_accel,
                    &profile.audio_codec,
                    &extra_args,
                    startup_timeout,
                    read_timeout,
                    is_hls_url,
                    cancel,
                    &mut on_event,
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

async fn open_validated_upstream_response(
    http: &HttpClientPool,
    upstream: &ResolvedUpstream,
    startup_timeout: Duration,
    cancel: &CancellationToken,
) -> Result<Option<Response>> {
    let ua = upstream.user_agent.clone();
    let headers = upstream.headers.clone();
    let connect_fut = tokio::time::timeout(
        startup_timeout,
        send_with_ssrf_redirects_with_policy(
            http,
            Method::GET,
            upstream.dial_url.as_str(),
            scope_policy(upstream.allow_private),
            true,
            MAX_SSRF_REDIRECT_HOPS,
            move |rb, is_same_origin| {
                add_source_headers(rb, ua.as_deref(), &headers, is_same_origin)
            },
        ),
    );
    let resp = tokio::select! {
        _ = cancel.cancelled() => return Ok(None),
        res = connect_fut => res
            .map_err(|_| MonarrError::Network("upstream connect timed out".into()))??,
    };

    if !resp.status().is_success() {
        return Err(MonarrError::Network(format!(
            "upstream stream returned HTTP {}",
            resp.status().as_u16()
        )));
    }
    Ok(Some(resp))
}

#[allow(clippy::too_many_arguments)]
async fn pump_direct_ts<F>(
    cfg: &LiveTvModuleConfig,
    http: &HttpClientPool,
    admission: &SharedAdmissionController,
    memory: &MemoryPressureMonitor,
    upstream: &ResolvedUpstream,
    extra_args: &[String],
    startup_timeout: Duration,
    read_timeout: Duration,
    cancel: CancellationToken,
    on_event: &mut F,
) -> Result<()>
where
    F: FnMut(PumpEvent) -> bool,
{
    let Some(mut resp) =
        open_validated_upstream_response(http, upstream, startup_timeout, &cancel).await?
    else {
        return Ok(());
    };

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
            admission,
            memory,
            upstream,
            extra_args,
            startup_timeout,
            read_timeout,
            cancel,
            on_event,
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
                                admission,
                                memory,
                                upstream,
                                extra_args,
                                startup_timeout,
                                read_timeout,
                                cancel,
                                on_event,
                            ).await;
                        }
                        first_chunk = false;
                        for aligned in framer.push(&raw) {
                            if !on_event(PumpEvent::Ts {
                                chunk: aligned,
                                pat: framer.latest_pat().cloned(),
                                pmt: framer.latest_pmt().cloned(),
                            }) {
                                return Ok(());
                            }
                        }
                    }
                    Ok(Ok(None)) => {
                        if let Some(rem) = framer.flush() {
                            let _ = on_event(PumpEvent::Ts {
                                chunk: rem,
                                pat: framer.latest_pat().cloned(),
                                pmt: framer.latest_pmt().cloned(),
                            });
                        }
                        return Err(MonarrError::Network("upstream stream closed (EOF)".into()));
                    }
                    Ok(Err(e)) => {
                        let msg = monarr_kernel::redact_error(&MonarrError::Network(e.to_string()));
                        return Err(MonarrError::Network(format!("upstream stream read error: {msg}")));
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
    admission: &SharedAdmissionController,
    memory: &MemoryPressureMonitor,
    upstream: &ResolvedUpstream,
    extra_args: &[String],
    startup_timeout: Duration,
    read_timeout: Duration,
    cancel: CancellationToken,
    on_event: &mut F,
) -> Result<()>
where
    F: FnMut(PumpEvent) -> bool,
{
    let mut framer = TsSyncFramer::new();
    let res = follow_hls_playlist(
        http,
        upstream.dial_url.as_str(),
        upstream.allow_private,
        upstream.user_agent.as_deref(),
        &upstream.headers,
        startup_timeout,
        read_timeout,
        cancel.clone(),
        |raw| {
            for aligned in framer.push(&raw) {
                if !on_event(PumpEvent::Ts {
                    chunk: aligned,
                    pat: framer.latest_pat().cloned(),
                    pmt: framer.latest_pmt().cloned(),
                }) {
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
                http,
                admission,
                memory,
                upstream,
                extra_args,
                startup_timeout,
                read_timeout,
                true,
                cancel,
                on_event,
            )
            .await
        }
        Err(HlsFollowError::StreamError(e)) => Err(e),
    }
}

enum PipeOrHls {
    Pipe(Response, Bytes),
    Hls,
    Cancelled,
}

async fn probe_pipe_or_hls(
    http: &HttpClientPool,
    upstream: &ResolvedUpstream,
    startup_timeout: Duration,
    cancel: &CancellationToken,
) -> Result<PipeOrHls> {
    let Some(mut resp) =
        open_validated_upstream_response(http, upstream, startup_timeout, cancel).await?
    else {
        return Ok(PipeOrHls::Cancelled);
    };
    let ct = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    if ct.contains("mpegurl") {
        return Ok(PipeOrHls::Hls);
    }
    let first = tokio::select! {
        _ = cancel.cancelled() => return Ok(PipeOrHls::Cancelled),
        res = tokio::time::timeout(startup_timeout, resp.chunk()) => {
            match res {
                Ok(Ok(Some(c))) => c,
                Ok(Ok(None)) => return Err(MonarrError::Network("upstream stream closed (EOF)".into())),
                Ok(Err(e)) => {
                    let msg = monarr_kernel::redact_error(&MonarrError::Network(e.to_string()));
                    return Err(MonarrError::Network(format!("upstream stream read error: {msg}")));
                }
                Err(_) => return Err(MonarrError::Network("upstream stream startup timed out".into())),
            }
        }
    };
    if first.starts_with(b"#EXTM3U") {
        return Ok(PipeOrHls::Hls);
    }
    Ok(PipeOrHls::Pipe(resp, first))
}

#[allow(clippy::too_many_arguments)]
async fn pump_ffmpeg_remux<F>(
    cfg: &LiveTvModuleConfig,
    http: &HttpClientPool,
    admission: &SharedAdmissionController,
    memory: &MemoryPressureMonitor,
    upstream: &ResolvedUpstream,
    extra_args: &[String],
    startup_timeout: Duration,
    read_timeout: Duration,
    force_hls: bool,
    cancel: CancellationToken,
    on_event: &mut F,
) -> Result<()>
where
    F: FnMut(PumpEvent) -> bool,
{
    if memory.pressure_level() == MemoryPressureLevel::Hard {
        return Err(MonarrError::Policy(
            "blocking ffmpeg_remux under Hard memory pressure".into(),
        ));
    }
    let _permit = tokio::select! {
        _ = cancel.cancelled() => return Ok(()),
        res = admission.acquire_ffmpeg() => res?,
    };

    if !force_hls {
        match probe_pipe_or_hls(http, upstream, startup_timeout, &cancel).await? {
            PipeOrHls::Cancelled => return Ok(()),
            PipeOrHls::Pipe(resp, first) => {
                if cancel.is_cancelled() {
                    return Ok(());
                }
                let args = try_build_live_remux_args("pipe:0", None, extra_args)?;
                return pump_ffmpeg_stdout_with_pipe(
                    &cfg.ffmpeg_bin,
                    &args,
                    Some((resp, first)),
                    startup_timeout,
                    read_timeout,
                    cancel,
                    on_event,
                )
                .await;
            }
            PipeOrHls::Hls => {}
        }
    }

    let _proxy = SsrfForwardProxy::start_for(http.clone(), upstream).await?;
    let args = inject_http_proxy_arg(
        try_build_live_remux_args(
            upstream.dial_url.as_str(),
            upstream.user_agent.as_deref(),
            extra_args,
        )?,
        &_proxy.proxy_url(),
    );
    pump_ffmpeg_stdout_with_pipe(
        &cfg.ffmpeg_bin,
        &args,
        None,
        startup_timeout,
        read_timeout,
        cancel,
        on_event,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn pump_ffmpeg_transcode_ts<F>(
    cfg: &LiveTvModuleConfig,
    http: &HttpClientPool,
    upstream: &ResolvedUpstream,
    hw_accel: monarr_core::HwAccelMode,
    audio_codec: &str,
    extra_args: &[String],
    startup_timeout: Duration,
    read_timeout: Duration,
    force_hls: bool,
    cancel: CancellationToken,
    on_event: &mut F,
) -> Result<()>
where
    F: FnMut(PumpEvent) -> bool,
{
    if !force_hls {
        match probe_pipe_or_hls(http, upstream, startup_timeout, &cancel).await? {
            PipeOrHls::Cancelled => return Ok(()),
            PipeOrHls::Pipe(resp, first) => {
                if cancel.is_cancelled() {
                    return Ok(());
                }
                let args = try_build_live_transcode_ts_args(
                    "pipe:0",
                    hw_accel,
                    audio_codec,
                    None,
                    extra_args,
                )?;
                return pump_ffmpeg_stdout_with_pipe(
                    &cfg.ffmpeg_bin,
                    &args,
                    Some((resp, first)),
                    startup_timeout,
                    read_timeout,
                    cancel,
                    on_event,
                )
                .await;
            }
            PipeOrHls::Hls => {}
        }
    }

    let _proxy = SsrfForwardProxy::start_for(http.clone(), upstream).await?;
    let args = inject_http_proxy_arg(
        try_build_live_transcode_ts_args(
            upstream.dial_url.as_str(),
            hw_accel,
            audio_codec,
            upstream.user_agent.as_deref(),
            extra_args,
        )?,
        &_proxy.proxy_url(),
    );
    pump_ffmpeg_stdout_with_pipe(
        &cfg.ffmpeg_bin,
        &args,
        None,
        startup_timeout,
        read_timeout,
        cancel,
        on_event,
    )
    .await
}

fn spawn_stderr_tail_collector(
    stderr: Option<tokio::process::ChildStderr>,
) -> (
    Arc<std::sync::Mutex<Vec<u8>>>,
    Option<tokio::task::JoinHandle<()>>,
) {
    let tail = Arc::new(std::sync::Mutex::new(Vec::with_capacity(
        MAX_FFMPEG_STDERR_TAIL,
    )));
    let Some(mut err_stream) = stderr else {
        return (tail, None);
    };
    let tail_clone = Arc::clone(&tail);
    let handle = tokio::spawn(async move {
        let mut buf = [0u8; 1024];
        while let Ok(n) = err_stream.read(&mut buf).await {
            if n == 0 {
                break;
            }
            if let Ok(mut guard) = tail_clone.lock() {
                if guard.len() + n > MAX_FFMPEG_STDERR_TAIL {
                    let drop_n = (guard.len() + n).saturating_sub(MAX_FFMPEG_STDERR_TAIL);
                    let drain_n = drop_n.min(guard.len());
                    guard.drain(0..drain_n);
                }
                guard.extend_from_slice(&buf[..n]);
            }
        }
    });
    (tail, Some(handle))
}

fn format_stderr_tail(tail: &Arc<std::sync::Mutex<Vec<u8>>>) -> String {
    let bytes = tail.lock().map(|g| g.clone()).unwrap_or_default();
    if bytes.is_empty() {
        return String::new();
    }
    let text = String::from_utf8_lossy(&bytes);
    let clean = monarr_core::redact_url_secrets(text.trim());
    if clean.is_empty() {
        String::new()
    } else {
        format!(": {}", clean.chars().take(400).collect::<String>())
    }
}

async fn kill_and_wait_bounded(child: &mut tokio::process::Child) {
    let _ = child.kill().await;
    let _ = tokio::time::timeout(Duration::from_secs(3), child.wait()).await;
}

#[allow(clippy::too_many_arguments)]
async fn pump_ffmpeg_transcode_hls<F>(
    cfg: &LiveTvModuleConfig,
    http: &HttpClientPool,
    data_dir: &Path,
    channel_id: &str,
    profile_id: &str,
    upstream: &ResolvedUpstream,
    hw_accel: monarr_core::HwAccelMode,
    audio_codec: &str,
    extra_args: &[String],
    startup_timeout: Duration,
    read_timeout: Duration,
    cancel: CancellationToken,
    on_event: &mut F,
) -> Result<()>
where
    F: FnMut(PumpEvent) -> bool,
{
    let hls_dir = LiveHlsDir::create_for_profile(data_dir, channel_id, profile_id)?;
    let out_m3u8 = hls_dir.playlist_path();

    let is_hls_url = upstream.dial_url.to_ascii_lowercase().contains(".m3u8");
    let mut pipe_source: Option<(Response, Bytes)> = None;
    let mut _proxy: Option<SsrfForwardProxy> = None;

    if !is_hls_url {
        match probe_pipe_or_hls(http, upstream, startup_timeout, &cancel).await? {
            PipeOrHls::Cancelled => return Ok(()),
            PipeOrHls::Pipe(resp, first) => {
                if cancel.is_cancelled() {
                    return Ok(());
                }
                pipe_source = Some((resp, first));
            }
            PipeOrHls::Hls => {}
        }
    }

    let args = if pipe_source.is_some() {
        try_build_live_transcode_hls_args(
            "pipe:0",
            &out_m3u8,
            hw_accel,
            audio_codec,
            None,
            extra_args,
        )?
    } else {
        let proxy = SsrfForwardProxy::start_for(http.clone(), upstream).await?;
        let built = inject_http_proxy_arg(
            try_build_live_transcode_hls_args(
                upstream.dial_url.as_str(),
                &out_m3u8,
                hw_accel,
                audio_codec,
                upstream.user_agent.as_deref(),
                extra_args,
            )?,
            &proxy.proxy_url(),
        );
        _proxy = Some(proxy);
        built
    };

    debug!(
        bin = %cfg.ffmpeg_bin,
        argv = ?redact_ffmpeg_argv(&args),
        "spawning live HLS ffmpeg transcode"
    );

    let mut cmd = crate::dvr::sanitized_ffmpeg_command(&cfg.ffmpeg_bin);
    cmd.args(&args)
        .stdin(if pipe_source.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = cmd
        .spawn()
        .map_err(|e| MonarrError::Internal(format!("spawn ffmpeg failed: {e}")))?;

    let (stderr_tail, stderr_handle) = spawn_stderr_tail_collector(child.stderr.take());
    let feed_cancel = cancel.child_token();
    let feeder_handle = if let Some((resp, first)) = pipe_source {
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| MonarrError::Internal("ffmpeg stdin pipe missing".into()))?;
        let fc = feed_cancel.clone();
        Some(tokio::spawn(async move {
            feed_http_response_to_stdin(resp, first, stdin, read_timeout, fc).await;
        }))
    } else {
        None
    };

    // Poll HLS segment growth at 4 Hz after an initial 200 ms startup delay so `Streaming`
    // transitions promptly without emitting an immediate t=0 zero-byte tick.
    let start_at = tokio::time::Instant::now();
    let mut saw_output = false;
    let mut sample_tick = tokio::time::interval_at(
        start_at + Duration::from_millis(200),
        Duration::from_millis(250),
    );
    sample_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut quota_tick =
        tokio::time::interval_at(start_at + Duration::from_secs(5), Duration::from_secs(5));
    quota_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut last_sizes: HashMap<OsString, u64> = HashMap::new();
    let dir_path = hls_dir.dir().to_path_buf();

    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                feed_cancel.cancel();
                kill_and_wait_bounded(&mut child).await;
                if let Some(h) = feeder_handle {
                    h.abort();
                }
                if let Some(h) = stderr_handle {
                    h.abort();
                }
                return Ok(());
            }
            status = child.wait() => {
                feed_cancel.cancel();
                if let Some(h) = feeder_handle {
                    h.abort();
                }
                if let Some(h) = stderr_handle {
                    let _ = tokio::time::timeout(Duration::from_millis(200), h).await;
                }
                let diag = format_stderr_tail(&stderr_tail);
                return match status {
                    Ok(st) if st.success() => Err(MonarrError::Network(format!("ffmpeg HLS exited (EOF){diag}"))),
                    Ok(st) => Err(MonarrError::Network(format!("ffmpeg HLS exited with {st}{diag}"))),
                    Err(e) => Err(MonarrError::Network(format!("ffmpeg HLS wait error: {e}{diag}"))),
                };
            }
            _ = sample_tick.tick() => {
                let p = dir_path.clone();
                let curr = tokio::task::spawn_blocking(move || sample_hls_dir_sizes(&p))
                    .await
                    .unwrap_or_default();
                let mut delta = 0u64;
                for (name, sz) in &curr {
                    let prev = last_sizes.get(name).copied().unwrap_or(0);
                    delta = delta.saturating_add(sz.saturating_sub(prev));
                }
                if delta > 0 {
                    saw_output = true;
                }
                last_sizes = curr;
                if !saw_output && start_at.elapsed() >= startup_timeout {
                    feed_cancel.cancel();
                    kill_and_wait_bounded(&mut child).await;
                    if let Some(h) = feeder_handle {
                        h.abort();
                    }
                    if let Some(h) = stderr_handle {
                        let _ = tokio::time::timeout(Duration::from_millis(200), h).await;
                    }
                    let diag = format_stderr_tail(&stderr_tail);
                    return Err(MonarrError::Network(format!(
                        "ffmpeg HLS startup timed out before producing segments{diag}"
                    )));
                }
                if !on_event(PumpEvent::HlsDiskBytes(delta)) {
                    feed_cancel.cancel();
                    kill_and_wait_bounded(&mut child).await;
                    if let Some(h) = feeder_handle {
                        h.abort();
                    }
                    if let Some(h) = stderr_handle {
                        h.abort();
                    }
                    return Ok(());
                }
            }
            _ = quota_tick.tick() => {
                let p = dir_path.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    enforce_hls_dir_quota(&p, MAX_CHANNEL_HLS_BYTES)
                })
                .await;
            }
        }
    }
}

async fn copy_bidirectional_with_idle_timeout(
    client: &mut TcpStream,
    upstream: &mut TcpStream,
    idle_timeout: Duration,
    cancel: &CancellationToken,
) {
    let (mut cr, mut cw) = client.split();
    let (mut ur, mut uw) = upstream.split();
    let mut c_buf = [0u8; 8192];
    let mut u_buf = [0u8; 8192];
    let mut c_eof = false;
    let mut u_eof = false;
    let timer = tokio::time::sleep(idle_timeout);
    tokio::pin!(timer);
    while !(c_eof && u_eof) {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            _ = &mut timer => break,
            res = cr.read(&mut c_buf), if !c_eof => {
                match res {
                    Ok(0) => {
                        c_eof = true;
                        let _ = uw.shutdown().await;
                    }
                    Ok(n) => {
                        timer.as_mut().reset(tokio::time::Instant::now() + idle_timeout);
                        if !matches!(
                            tokio::time::timeout(idle_timeout, uw.write_all(&c_buf[..n])).await,
                            Ok(Ok(()))
                        ) {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
            res = ur.read(&mut u_buf), if !u_eof => {
                match res {
                    Ok(0) => {
                        u_eof = true;
                        let _ = cw.shutdown().await;
                    }
                    Ok(n) => {
                        timer.as_mut().reset(tokio::time::Instant::now() + idle_timeout);
                        if !matches!(
                            tokio::time::timeout(idle_timeout, cw.write_all(&u_buf[..n])).await,
                            Ok(Ok(()))
                        ) {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        }
    }
}

async fn feed_http_response_to_stdin(
    mut resp: Response,
    first_chunk: Bytes,
    mut stdin: tokio::process::ChildStdin,
    read_timeout: Duration,
    cancel: CancellationToken,
) {
    if !first_chunk.is_empty() && stdin.write_all(&first_chunk).await.is_err() {
        return;
    }
    loop {
        tokio::select! {
            _ = cancel.cancelled() => break,
            chunk_res = tokio::time::timeout(read_timeout, resp.chunk()) => {
                match chunk_res {
                    Ok(Ok(Some(chunk))) => {
                        if stdin.write_all(&chunk).await.is_err() {
                            break;
                        }
                    }
                    Ok(Ok(None)) => {
                        let _ = stdin.shutdown().await;
                        break;
                    }
                    Ok(Err(_)) | Err(_) => break,
                }
            }
        }
    }
}

async fn pump_ffmpeg_stdout_with_pipe<F>(
    ffmpeg_bin: &str,
    args: &[String],
    pipe_source: Option<(Response, Bytes)>,
    startup_timeout: Duration,
    read_timeout: Duration,
    cancel: CancellationToken,
    on_event: &mut F,
) -> Result<()>
where
    F: FnMut(PumpEvent) -> bool,
{
    debug!(
        bin = %ffmpeg_bin,
        argv = ?redact_ffmpeg_argv(args),
        "spawning live ffmpeg pipeline"
    );

    let mut child = crate::dvr::sanitized_ffmpeg_command(ffmpeg_bin)
        .args(args)
        .stdin(if pipe_source.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| MonarrError::Internal(format!("spawn ffmpeg failed: {e}")))?;

    let (stderr_tail, stderr_handle) = spawn_stderr_tail_collector(child.stderr.take());
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| MonarrError::Internal("ffmpeg stdout pipe missing".into()))?;

    let feed_cancel = cancel.child_token();
    let feeder_handle = if let Some((resp, first)) = pipe_source {
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| MonarrError::Internal("ffmpeg stdin pipe missing".into()))?;
        let fc = feed_cancel.clone();
        Some(tokio::spawn(async move {
            feed_http_response_to_stdin(resp, first, stdin, read_timeout, fc).await;
        }))
    } else {
        None
    };

    let mut framer = TsSyncFramer::new();
    let mut buf = vec![0u8; TS_CHUNK_TARGET_BYTES];
    let mut first = true;

    loop {
        let timeout = if first { startup_timeout } else { read_timeout };
        tokio::select! {
            _ = cancel.cancelled() => {
                feed_cancel.cancel();
                kill_and_wait_bounded(&mut child).await;
                if let Some(h) = feeder_handle {
                    h.abort();
                }
                if let Some(h) = stderr_handle {
                    h.abort();
                }
                return Ok(());
            }
            res = tokio::time::timeout(timeout, stdout.read(&mut buf)) => {
                match res {
                    Ok(Ok(0)) => {
                        if let Some(rem) = framer.flush() {
                            let _ = on_event(PumpEvent::Ts {
                                chunk: rem,
                                pat: framer.latest_pat().cloned(),
                                pmt: framer.latest_pmt().cloned(),
                            });
                        }
                        feed_cancel.cancel();
                        let _ = tokio::time::timeout(Duration::from_secs(3), child.wait()).await;
                        if let Some(h) = feeder_handle {
                            h.abort();
                        }
                        if let Some(h) = stderr_handle {
                            let _ = tokio::time::timeout(Duration::from_millis(200), h).await;
                        }
                        let diag = format_stderr_tail(&stderr_tail);
                        return Err(MonarrError::Network(format!("ffmpeg pipe reached EOF{diag}")));
                    }
                    Ok(Ok(n)) => {
                        first = false;
                        for aligned in framer.push(&buf[..n]) {
                            if !on_event(PumpEvent::Ts {
                                chunk: aligned,
                                pat: framer.latest_pat().cloned(),
                                pmt: framer.latest_pmt().cloned(),
                            }) {
                                feed_cancel.cancel();
                                kill_and_wait_bounded(&mut child).await;
                                if let Some(h) = feeder_handle {
                                    h.abort();
                                }
                                if let Some(h) = stderr_handle {
                                    h.abort();
                                }
                                return Ok(());
                            }
                        }
                    }
                    Ok(Err(e)) => {
                        feed_cancel.cancel();
                        kill_and_wait_bounded(&mut child).await;
                        if let Some(h) = feeder_handle {
                            h.abort();
                        }
                        if let Some(h) = stderr_handle {
                            let _ = tokio::time::timeout(Duration::from_millis(200), h).await;
                        }
                        let diag = format_stderr_tail(&stderr_tail);
                        return Err(MonarrError::Network(format!("ffmpeg stdout read error: {e}{diag}")));
                    }
                    Err(_) => {
                        feed_cancel.cancel();
                        kill_and_wait_bounded(&mut child).await;
                        if let Some(h) = feeder_handle {
                            h.abort();
                        }
                        if let Some(h) = stderr_handle {
                            let _ = tokio::time::timeout(Duration::from_millis(200), h).await;
                        }
                        let diag = format_stderr_tail(&stderr_tail);
                        return Err(MonarrError::Network(format!("ffmpeg stdout read timed out{diag}")));
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use monarr_kernel::{ContainerMemoryBudget, MIB};

    async fn spawn_http_mock() -> (SocketAddr, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    if req.starts_with("GET /redir ") {
                        let _ = sock
                            .write_all(
                                b"HTTP/1.1 302 Found\r\nLocation: http://169.254.169.254/latest/meta-data/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                            )
                            .await;
                    } else {
                        let _ = sock
                            .write_all(
                                b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                            )
                            .await;
                    }
                });
            }
        });
        (addr, handle)
    }

    async fn send_raw_via_proxy(proxy_addr: SocketAddr, raw_req: &str) -> String {
        let mut s = TcpStream::connect(proxy_addr).await.unwrap();
        s.write_all(raw_req.as_bytes()).await.unwrap();
        let mut out = Vec::new();
        let _ = tokio::time::timeout(Duration::from_secs(3), s.read_to_end(&mut out)).await;
        String::from_utf8_lossy(&out).to_string()
    }

    #[tokio::test]
    async fn ssrf_forward_proxy_enforces_ip_scope_policy_for_http_redirects_and_connect() {
        let (upstream_addr, mock_handle) = spawn_http_mock().await;
        let http = HttpClientPool::new().unwrap();

        let public_proxy = SsrfForwardProxy::start(http.clone(), false).await.unwrap();
        assert!(public_proxy.proxy_url().starts_with("http://monarr:"));
        let pub_addr = public_proxy.listen_addr();
        let pub_auth = public_proxy.proxy_auth_header().to_string();

        // Missing or wrong Proxy-Authorization must fail closed with 407 before dialing/SSRF eval.
        let r_unauth = send_raw_via_proxy(
            pub_addr,
            &format!(
                "GET http://{upstream_addr}/ok HTTP/1.1\r\nHost: {upstream_addr}\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert!(
            r_unauth.starts_with("HTTP/1.1 407"),
            "missing Proxy-Authorization must return 407: {r_unauth}"
        );
        let r_bad_auth = send_raw_via_proxy(
            pub_addr,
            &format!(
                "CONNECT {upstream_addr} HTTP/1.1\r\nHost: {upstream_addr}\r\nProxy-Authorization: Basic d3Jvbmc6bm9uY2U=\r\n\r\n"
            ),
        )
        .await;
        assert!(
            r_bad_auth.starts_with("HTTP/1.1 407"),
            "wrong Proxy-Authorization must return 407: {r_bad_auth}"
        );

        let r_priv = send_raw_via_proxy(
            pub_addr,
            &format!(
                "GET http://{upstream_addr}/ok HTTP/1.1\r\nHost: {upstream_addr}\r\nProxy-Authorization: {pub_auth}\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert!(
            r_priv.starts_with("HTTP/1.1 403"),
            "PublicOnly must block loopback: {r_priv}"
        );
        let r_conn_priv = send_raw_via_proxy(
            pub_addr,
            &format!("CONNECT {upstream_addr} HTTP/1.1\r\nHost: {upstream_addr}\r\nProxy-Authorization: {pub_auth}\r\n\r\n"),
        )
        .await;
        assert!(
            r_conn_priv.starts_with("HTTP/1.1 403"),
            "PublicOnly must block CONNECT to loopback: {r_conn_priv}"
        );
        drop(public_proxy);

        let lan_proxy = SsrfForwardProxy::start(http, true).await.unwrap();
        let lan_addr = lan_proxy.listen_addr();
        let lan_auth = lan_proxy.proxy_auth_header().to_string();
        let r_ok = send_raw_via_proxy(
            lan_addr,
            &format!(
                "GET http://{upstream_addr}/ok HTTP/1.1\r\nHost: {upstream_addr}\r\nProxy-Authorization: {lan_auth}\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert!(
            r_ok.starts_with("HTTP/1.1 200") && r_ok.ends_with("ok"),
            "AllowPrivateButBlockMetadata allows private upstream: {r_ok}"
        );

        let r_imds = send_raw_via_proxy(
            lan_addr,
            &format!(
                "GET http://169.254.169.254/latest/meta-data/ HTTP/1.1\r\nHost: 169.254.169.254\r\nProxy-Authorization: {lan_auth}\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert!(
            r_imds.starts_with("HTTP/1.1 403"),
            "AllowPrivateButBlockMetadata must block IMDS GET: {r_imds}"
        );

        let r_redir = send_raw_via_proxy(
            lan_addr,
            &format!(
                "GET http://{upstream_addr}/redir HTTP/1.1\r\nHost: {upstream_addr}\r\nProxy-Authorization: {lan_auth}\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert!(
            r_redir.starts_with("HTTP/1.1 403"),
            "AllowPrivateButBlockMetadata must block 302 redirect to IMDS: {r_redir}"
        );

        let r_conn_imds = send_raw_via_proxy(
            lan_addr,
            &format!(
                "CONNECT 169.254.169.254:80 HTTP/1.1\r\nHost: 169.254.169.254:80\r\nProxy-Authorization: {lan_auth}\r\n\r\n"
            ),
        )
        .await;
        assert!(
            r_conn_imds.starts_with("HTTP/1.1 403"),
            "AllowPrivateButBlockMetadata must block CONNECT to IMDS: {r_conn_imds}"
        );

        mock_handle.abort();
    }

    #[tokio::test]
    async fn inject_http_proxy_arg_sets_proxy_and_safe_protocol_whitelist() {
        let base = try_build_live_remux_args("https://example.com/live.m3u8", None, &[]).unwrap();
        let injected = inject_http_proxy_arg(base, "http://127.0.0.1:45678");
        let idx_proxy = injected
            .iter()
            .position(|a| a == "-http_proxy")
            .expect("-http_proxy inserted");
        let idx_i = injected.iter().position(|a| a == "-i").expect("-i present");
        assert!(idx_proxy < idx_i);
        assert_eq!(injected[idx_proxy + 1], "http://127.0.0.1:45678");
        let idx_wl = injected
            .iter()
            .position(|a| a == "-protocol_whitelist")
            .expect("-protocol_whitelist inserted");
        assert!(idx_wl < idx_i);
        assert_eq!(injected[idx_wl + 1], "http,https,tcp,tls,crypto");
    }

    #[tokio::test]
    async fn pump_ffmpeg_remux_waits_on_admission_permit_before_opening_upstream() {
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_srv = Arc::clone(&hits);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = listener.accept().await else {
                    break;
                };
                hits_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let _ = s.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await;
            }
        });

        let cfg = LiveTvModuleConfig::default();
        let http = HttpClientPool::new().unwrap();
        let budget = ContainerMemoryBudget::from_cgroup_limit(Some(256 * MIB));
        let admission = SharedAdmissionController::new(&budget);
        let memory = MemoryPressureMonitor::new(budget);
        let sem = admission.heavy_semaphore();
        let avail = sem.available_permits() as u32;
        let all_permits = sem.acquire_many_owned(avail).await.unwrap();

        let upstream = ResolvedUpstream {
            dial_url: Zeroizing::new(format!("http://{addr}/live.ts")),
            allow_private: true,
            user_agent: None,
            headers: HashMap::new(),
        };
        let cancel = CancellationToken::new();
        let cancel_clone = cancel.clone();
        let adm_clone = admission.clone();
        let task = tokio::spawn(async move {
            pump_ffmpeg_remux(
                &cfg,
                &http,
                &adm_clone,
                &memory,
                &upstream,
                &[],
                Duration::from_millis(200),
                Duration::from_millis(200),
                false,
                cancel_clone,
                &mut |_| false,
            )
            .await
        });

        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(
            hits.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "pump_ffmpeg_remux must acquire ffmpeg admission before dialing upstream"
        );

        drop(all_permits);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            hits.load(std::sync::atomic::Ordering::SeqCst) >= 1,
            "pump_ffmpeg_remux dials upstream once admission permit is freed"
        );
        cancel.cancel();
        let _ = task.await;
        srv.abort();
    }

    #[tokio::test]
    async fn pump_ffmpeg_transcode_hls_emits_disk_bytes_and_cleans_dir_on_stop() {
        let dir = tempfile::tempdir().unwrap();
        let fake_ffmpeg = dir.path().join("fake-ffmpeg-unit.sh");
        std::fs::write(
            &fake_ffmpeg,
            "#!/bin/sh\nfor last in \"$@\"; do :; done\ndir=\"${last%/*}\"\n[ -d \"$dir\" ] || mkdir -p \"$dir\"\nprintf '%4096s' '' > \"$dir/seg000.ts\"\nexec sleep 30\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&fake_ffmpeg, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let cfg = LiveTvModuleConfig {
            ffmpeg_bin: fake_ffmpeg.to_string_lossy().to_string(),
            ..Default::default()
        };
        let http = HttpClientPool::new().unwrap();
        let upstream = ResolvedUpstream {
            dial_url: Zeroizing::new("http://127.0.0.1:9999/live.m3u8".into()),
            allow_private: true,
            user_agent: None,
            headers: HashMap::new(),
        };
        let cancel = CancellationToken::new();
        let mut events: Vec<u64> = Vec::new();
        let res = tokio::time::timeout(
            Duration::from_secs(15),
            pump_ffmpeg_transcode_hls(
                &cfg,
                &http,
                dir.path(),
                "ch-unit-hls",
                "prof-unit",
                &upstream,
                monarr_core::HwAccelMode::None,
                "aac",
                &[],
                Duration::from_secs(15),
                Duration::from_secs(15),
                cancel,
                &mut |ev| {
                    if let PumpEvent::HlsDiskBytes(delta) = ev {
                        events.push(delta);
                        if delta >= 4096 {
                            return false;
                        }
                    }
                    true
                },
            ),
        )
        .await
        .expect("pump_ffmpeg_transcode_hls timed out waiting for HlsDiskBytes");

        assert!(res.is_ok(), "clean stop on false return: {res:?}");
        assert!(
            events.iter().copied().sum::<u64>() >= 4096,
            "expected >= 4096 HlsDiskBytes, got {events:?}"
        );
        assert!(
            !crate::proxy::live_hls::hls_dir_for_channel_profile(
                dir.path(),
                "ch-unit-hls",
                "prof-unit"
            )
            .exists(),
            "LiveHlsDir drop must unlink channel HLS directory on stop"
        );
    }

    type SeenRequests = Arc<std::sync::Mutex<Vec<(String, bool)>>>;

    /// Serves fixed bodies by path (`->URL` redirects there) and records each path with whether
    /// the request carried the header of the source.
    async fn spawn_header_recorder(
        routes: Vec<(&'static str, String)>,
    ) -> (SocketAddr, SeenRequests) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = SeenRequests::default();
        let log = Arc::clone(&seen);
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
                let path = req.split_whitespace().nth(1).unwrap_or("").to_string();
                let body = routes
                    .iter()
                    .find(|(p, _)| *p == path)
                    .map_or("", |(_, body)| body.as_str());
                log.lock()
                    .unwrap()
                    .push((path, req.contains("x-source-token: s3cret")));
                let resp = match body.strip_prefix("->") {
                    Some(url) => format!(
                        "HTTP/1.1 302 Found\r\nLocation: {url}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    ),
                    None => format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    ),
                };
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.shutdown().await;
            }
        });
        (addr, seen)
    }

    fn seen(log: &SeenRequests) -> Vec<(String, bool)> {
        std::mem::take(&mut *log.lock().unwrap())
    }

    #[tokio::test]
    async fn source_headers_reach_hls_and_ffmpeg_but_never_another_host() {
        let (other, other_log) = spawn_header_recorder(vec![]).await;
        let playlist = format!(
            "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:1\n#EXTINF:1,\nown.ts\n#EXTINF:1,\nhttp://{other}/listed.ts\n#EXTINF:1,\nmoved.ts\n#EXT-X-ENDLIST\n"
        );
        let (origin, origin_log) = spawn_header_recorder(vec![
            ("/live.m3u8", playlist),
            ("/own.ts", "segment".into()),
            ("/moved.ts", format!("->http://{other}/redirected.ts")),
        ])
        .await;
        let upstream = ResolvedUpstream {
            dial_url: Zeroizing::new(format!("http://{origin}/live.m3u8")),
            allow_private: true,
            user_agent: None,
            headers: HashMap::from([("X-Source-Token".into(), "s3cret".into())]),
        };
        let http = HttpClientPool::new().unwrap();
        let on = |path: &str| (path.to_string(), true);
        let off = |path: &str| (path.to_string(), false);

        follow_hls_playlist(
            &http,
            upstream.dial_url.as_str(),
            upstream.allow_private,
            None,
            &upstream.headers,
            Duration::from_secs(5),
            Duration::from_secs(5),
            CancellationToken::new(),
            |_| true,
        )
        .await
        .unwrap();
        assert_eq!(
            seen(&origin_log),
            [on("/live.m3u8"), on("/own.ts"), on("/moved.ts")]
        );
        assert_eq!(seen(&other_log), [off("/listed.ts"), off("/redirected.ts")]);

        // ffmpeg itself knows nothing of the headers; the proxy adds them.
        let proxy = SsrfForwardProxy::start_for(http, &upstream).await.unwrap();
        for url in [
            format!("http://{origin}/own.ts"),
            format!("http://{origin}/moved.ts"),
            format!("http://{other}/listed.ts"),
        ] {
            let reply = send_raw_via_proxy(
                proxy.listen_addr(),
                &format!(
                    "GET {url} HTTP/1.1\r\nHost: x\r\nProxy-Authorization: {}\r\n\r\n",
                    proxy.proxy_auth_header()
                ),
            )
            .await;
            assert!(reply.starts_with("HTTP/1.1 200"), "{url}: {reply}");
        }
        assert_eq!(seen(&origin_log), [on("/own.ts"), on("/moved.ts")]);
        assert_eq!(seen(&other_log), [off("/redirected.ts"), off("/listed.ts")]);
    }
}
