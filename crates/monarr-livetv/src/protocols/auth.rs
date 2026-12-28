use axum::extract::ConnectInfo;
use axum::http::{Extensions, HeaderMap};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use chrono::{DateTime, Utc};
use monarr_core::{MonarrError, Result, SecretVault};
use monarr_db::livetv::{
    derive_livetv_pepper, LiveTvChannelFilter, LiveTvChannelGroupRow, LiveTvChannelProfileRow,
    LiveTvChannelRow, LiveTvClientTokenRow, LiveTvStreamProfileRow,
};
use monarr_db::Database;
use ring::hmac;
use ring::rand::{SecureRandom, SystemRandom};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

/// Response header emitted by auth failure handlers so `monarr-web` `AuthRateLimiter` records a
/// failed attempt and strips the header before egress.
pub const X_MONARR_AUTH_FAILED_HEADER: &str = "x-monarr-auth-failed";

/// Build a fail-closed `401 Unauthorized` response marked for `AuthRateLimiter` accounting.
pub fn unauthorized_response(body: &'static str) -> axum::response::Response {
    use axum::http::{header, HeaderValue, StatusCode};
    use axum::response::IntoResponse;
    let mut resp = (StatusCode::UNAUTHORIZED, body).into_response();
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp.headers_mut()
        .insert(X_MONARR_AUTH_FAILED_HEADER, HeaderValue::from_static("1"));
    resp
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientProtocolScope {
    Hdhr,
    Xc,
    M3u,
    Vod,
}

#[derive(Debug, Clone)]
pub struct ScopedChannel {
    pub channel: LiveTvChannelRow,
    pub effective_number: f64,
    pub group: Option<LiveTvChannelGroupRow>,
}

/// Generate a fresh high-entropy Live TV client token:
/// `(raw_token = "ltv_<43-b64url>", token_prefix, sha256_hex_hash)`.
pub fn generate_client_token() -> Result<(String, String, String)> {
    let rng = SystemRandom::new();
    let mut raw_bytes = [0u8; 32];
    rng.fill(&mut raw_bytes)
        .map_err(|_| MonarrError::Internal("CSPRNG failed generating client token".into()))?;
    let b64 = URL_SAFE_NO_PAD.encode(raw_bytes);
    let raw_token = format!("ltv_{b64}");
    let prefix: String = raw_token.chars().take(12).collect();
    let hash = hash_client_token(&raw_token);
    Ok((raw_token, prefix, hash))
}

/// Compute lowercase hex SHA-256 hash of a raw client token.
pub fn hash_client_token(raw_token: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(raw_token.trim().as_bytes());
    hex::encode(hasher.finalize())
}

/// Generate a server-random `>=128`-bit XC password (`192`-bit entropy) and compute its
/// zero-Argon2id peppered HMAC digest (`<salt_hex>:<hmac_hex>`).
pub fn generate_xc_password(vault: &SecretVault) -> Result<(String, String)> {
    let rng = SystemRandom::new();
    let mut pw_bytes = [0u8; 24];
    let mut salt = [0u8; 16];
    rng.fill(&mut pw_bytes)
        .map_err(|_| MonarrError::Internal("CSPRNG failed generating XC password".into()))?;
    rng.fill(&mut salt)
        .map_err(|_| MonarrError::Internal("CSPRNG failed generating XC salt".into()))?;
    let raw_password = URL_SAFE_NO_PAD.encode(pw_bytes);
    let stored_hash = hash_xc_password(vault, &salt, &raw_password);
    Ok((raw_password, stored_hash))
}

/// Compute `HMAC-SHA256(livetv_pepper, salt || password)` encoded as `<salt_hex>:<mac_hex>`.
pub fn hash_xc_password(vault: &SecretVault, salt: &[u8], password: &str) -> String {
    let pepper = derive_livetv_pepper(vault);
    let key = hmac::Key::new(hmac::HMAC_SHA256, pepper.as_slice());
    let mut msg = Vec::with_capacity(salt.len() + password.len());
    msg.extend_from_slice(salt);
    msg.extend_from_slice(password.as_bytes());
    let tag = hmac::sign(&key, &msg);
    format!("{}:{}", hex::encode(salt), hex::encode(tag.as_ref()))
}

/// Verify an XC password candidate in constant time using `ring::hmac::verify` (`0 B` Argon2id RAM).
pub fn verify_xc_password(vault: &SecretVault, stored_hash: &str, candidate: &str) -> bool {
    let Some((salt_hex, mac_hex)) = stored_hash.trim().split_once(':') else {
        return false;
    };
    let (Ok(salt), Ok(mac)) = (hex::decode(salt_hex), hex::decode(mac_hex)) else {
        return false;
    };
    let pepper = derive_livetv_pepper(vault);
    let key = hmac::Key::new(hmac::HMAC_SHA256, pepper.as_slice());
    let mut msg = Vec::with_capacity(salt.len() + candidate.len());
    msg.extend_from_slice(&salt);
    msg.extend_from_slice(candidate.as_bytes());
    hmac::verify(&key, &msg, &mac).is_ok()
}

/// Normalize IPv4-mapped IPv6 addresses (`::ffff:a.b.c.d`) into plain `IpAddr::V4`.
pub fn normalize_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6
            .to_ipv4_mapped()
            .map(IpAddr::V4)
            .unwrap_or(IpAddr::V6(v6)),
        IpAddr::V4(v4) => IpAddr::V4(v4),
    }
}

/// Extract the direct TCP peer IP from Axum `ConnectInfo<SocketAddr>` extension.
pub fn extract_peer_ip(extensions: &Extensions) -> Option<IpAddr> {
    extensions
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(sa)| normalize_ip(sa.ip()))
}

/// Detect whether any reverse-proxy forwarding header is present on the request.
pub fn has_proxy_forwarding_header(headers: &HeaderMap) -> bool {
    const PROXY_HEADERS: &[&str] = &[
        "x-forwarded-for",
        "x-forwarded-host",
        "x-forwarded-proto",
        "x-real-ip",
        "forwarded",
        "cf-connecting-ip",
        "true-client-ip",
    ];
    PROXY_HEADERS.iter().any(|h| headers.contains_key(*h))
}

/// Return `true` ONLY when `peer_ip` is a direct loopback/RFC1918/ULA LAN peer with ZERO
/// reverse-proxy forwarding headers (fail-closed when `peer_ip` is unknown or proxied).
pub fn is_direct_lan_peer(peer_ip: Option<IpAddr>, headers: &HeaderMap) -> bool {
    if has_proxy_forwarding_header(headers) {
        return false;
    }
    let Some(ip) = peer_ip.map(normalize_ip) else {
        return false;
    };
    match ip {
        IpAddr::V4(v4) => v4.is_loopback() || v4.is_private(),
        IpAddr::V6(v6) => {
            let seg0 = v6.segments()[0];
            let is_ula = (seg0 & 0xfe00) == 0xfc00;
            v6.is_loopback() || is_ula
        }
    }
}

/// Evaluate whether `ip` is permitted by a JSON array of CIDR blocks or single IPs.
/// An empty allowlist (`[]` or empty string) permits any IP; malformed JSON or a non-empty
/// allowlist with `ip == None` fails **closed** (`false`).
pub fn ip_allowed_by_cidrs(ip: Option<IpAddr>, allowed_cidrs_json: &str) -> bool {
    let raw = allowed_cidrs_json.trim();
    if raw.is_empty() {
        return true;
    }
    let Ok(entries) = serde_json::from_str::<Vec<String>>(raw) else {
        return false;
    };
    let trimmed: Vec<&str> = entries
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    if trimmed.is_empty() {
        return true;
    }
    let Some(peer) = ip.map(normalize_ip) else {
        return false;
    };
    trimmed.iter().any(|cidr| ip_matches_cidr(peer, cidr))
}

pub fn ip_matches_cidr(ip: IpAddr, cidr: &str) -> bool {
    let ip = normalize_ip(ip);
    if let Some((net_str, prefix_str)) = cidr.split_once('/') {
        let Ok(prefix) = prefix_str.trim().parse::<u32>() else {
            return false;
        };
        let Ok(net_ip) = net_str.trim().parse::<IpAddr>() else {
            return false;
        };
        match (ip, normalize_ip(net_ip)) {
            (IpAddr::V4(a), IpAddr::V4(b)) => {
                if prefix > 32 {
                    return false;
                }
                let mask: u32 = if prefix == 0 {
                    0
                } else {
                    !0u32 << (32 - prefix)
                };
                (u32::from(a) & mask) == (u32::from(b) & mask)
            }
            (IpAddr::V6(a), IpAddr::V6(b)) => {
                if prefix > 128 {
                    return false;
                }
                let mask: u128 = if prefix == 0 {
                    0
                } else {
                    !0u128 << (128 - prefix)
                };
                (u128::from(a) & mask) == (u128::from(b) & mask)
            }
            _ => false,
        }
    } else if let Ok(exact) = cidr.trim().parse::<IpAddr>() {
        ip == normalize_ip(exact)
    } else {
        false
    }
}

pub(crate) fn is_client_active(row: &LiveTvClientTokenRow) -> bool {
    if !row.enabled || row.revoked_at.is_some() {
        return false;
    }
    if let Some(exp_s) = row.expires_at.as_deref().filter(|s| !s.trim().is_empty()) {
        let Ok(exp_dt) = DateTime::parse_from_rfc3339(exp_s.trim()) else {
            // Fail closed on corrupt non-empty expires_at timestamps.
            return false;
        };
        if exp_dt.with_timezone(&Utc) <= Utc::now() {
            return false;
        }
    }
    true
}

pub fn is_token_active_and_scoped(
    row: &LiveTvClientTokenRow,
    scope: ClientProtocolScope,
    peer_ip: Option<IpAddr>,
) -> bool {
    if !is_client_active(row) {
        return false;
    }
    let scope_ok = match scope {
        ClientProtocolScope::Hdhr => row.allow_hdhr,
        ClientProtocolScope::Xc => row.allow_xc,
        ClientProtocolScope::M3u => row.allow_m3u,
        ClientProtocolScope::Vod => row.allow_vod,
    };
    if !scope_ok {
        return false;
    }
    ip_allowed_by_cidrs(peer_ip, &row.allowed_cidrs_json)
}

/// Authenticate a scoped `ltv_*` client token for `scope` + `peer_ip`, calling throttled
/// `touch_livetv_client_token` on success.
pub async fn authenticate_client_token(
    db: &Database,
    raw_token: &str,
    scope: ClientProtocolScope,
    peer_ip: Option<IpAddr>,
) -> Result<Option<LiveTvClientTokenRow>> {
    let trimmed = raw_token.trim();
    if trimmed.is_empty() || !trimmed.starts_with("ltv_") {
        return Ok(None);
    }
    let hash = hash_client_token(trimmed);
    let Some(row) = db.find_livetv_client_token_by_hash(&hash).await? else {
        return Ok(None);
    };
    if !is_token_active_and_scoped(&row, scope, peer_ip) {
        return Ok(None);
    }
    let ip_s = peer_ip.map(|ip| ip.to_string());
    let _ = db.touch_livetv_client_token(&row.id, ip_s.as_deref()).await;
    Ok(Some(row))
}

/// Authenticate an Xtream Codes `(username, password)` pair via constant-time `HMAC-SHA256`,
/// enforcing `allow_xc`, CIDR allowlist, revocation, and expiry.
pub async fn authenticate_xc_credentials(
    db: &Database,
    vault: &SecretVault,
    username: &str,
    password: &str,
    scope: ClientProtocolScope,
    peer_ip: Option<IpAddr>,
) -> Result<Option<LiveTvClientTokenRow>> {
    let user = username.trim();
    if user.is_empty() || password.is_empty() {
        return Ok(None);
    }
    let Some(row) = db.find_livetv_client_token_by_xc_username(user).await? else {
        return Ok(None);
    };
    let Some(stored_hash) = row.xc_password_hash.as_deref() else {
        return Ok(None);
    };
    if !verify_xc_password(vault, stored_hash, password) {
        return Ok(None);
    }
    if !is_token_active_and_scoped(&row, scope, peer_ip) {
        return Ok(None);
    }
    let ip_s = peer_ip.map(|ip| ip.to_string());
    let _ = db.touch_livetv_client_token(&row.id, ip_s.as_deref()).await;
    Ok(Some(row))
}

/// Normalize the advertised base URL (`http://host:port`), stripping IPv4-mapped IPv6
/// brackets `[::ffff:192.168.1.5]:8787` -> `192.168.1.5:8787` for Plex/Emby HDHR compatibility.
/// Untrusted `X-Forwarded-Proto` headers are ignored by default (`P2-05`).
pub fn normalize_base_url(configured: Option<&str>, headers: &HeaderMap) -> String {
    normalize_base_url_with_proxy(configured, headers, false)
}

/// Normalize the advertised base URL, honoring `X-Forwarded-Proto` strictly when the caller
/// has verified a trusted reverse-proxy peer (`trust_forwarded_proto == true`).
pub fn normalize_base_url_with_proxy(
    configured: Option<&str>,
    headers: &HeaderMap,
    trust_forwarded_proto: bool,
) -> String {
    if let Some(cfg_url) = configured.map(str::trim).filter(|s| !s.is_empty()) {
        return strip_ipv4_mapped_in_url(cfg_url.trim_end_matches('/'));
    }
    let scheme = if trust_forwarded_proto {
        headers
            .get("x-forwarded-proto")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| matches!(*s, "http" | "https"))
            .unwrap_or("http")
    } else {
        "http"
    };
    let raw_host = headers
        .get(axum::http::header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("127.0.0.1:8787");
    let clean_host = sanitize_host_header(raw_host).unwrap_or_else(|| "127.0.0.1:8787".to_string());
    format!("{scheme}://{clean_host}")
}

/// Strictly validate and normalize an HTTP `Host` header (`hostname[:port]`, `ipv4[:port]`, or
/// `[ipv6][:port]`), rejecting CR/LF, whitespace, quotes, userinfo, and path/query characters.
pub fn sanitize_host_header(raw_host: &str) -> Option<String> {
    let normalized = normalize_host_header(raw_host);
    if normalized.is_empty() || normalized.len() > 255 {
        return None;
    }
    if !normalized
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':' | b'[' | b']'))
    {
        return None;
    }
    if let Some(rest) = normalized.strip_prefix('[') {
        let (ip_part, after) = rest.split_once(']')?;
        let _v6: Ipv6Addr = ip_part.parse().ok()?;
        if !after.is_empty() {
            let port_s = after.strip_prefix(':')?;
            let port: u16 = port_s.parse().ok()?;
            if port == 0 {
                return None;
            }
        }
        return Some(normalized);
    }
    if normalized.contains('[') || normalized.contains(']') {
        return None;
    }
    if let Some((host, port_s)) = normalized.rsplit_once(':') {
        if host.is_empty() || host.contains(':') {
            // Bare unbracketed IPv6 without port
            let v6: Ipv6Addr = normalized.parse().ok()?;
            return Some(format!("[{v6}]"));
        }
        let port: u16 = port_s.parse().ok()?;
        if port == 0 {
            return None;
        }
        if host.starts_with('.') || host.ends_with('.') || host.contains("..") {
            return None;
        }
        return Some(normalized);
    }
    if normalized.starts_with('.') || normalized.ends_with('.') || normalized.contains("..") {
        return None;
    }
    Some(normalized)
}

pub fn normalize_host_header(raw_host: &str) -> String {
    let trimmed = raw_host.trim();
    if let Some(rest) = trimmed.strip_prefix('[') {
        if let Some((ip_part, after)) = rest.split_once(']') {
            if let Ok(v6) = ip_part.parse::<Ipv6Addr>() {
                if let Some(v4) = v6.to_ipv4_mapped() {
                    return format!("{v4}{after}");
                }
            }
        }
    }
    if let Ok(v6) = trimmed.parse::<Ipv6Addr>() {
        if let Some(v4) = v6.to_ipv4_mapped() {
            return v4.to_string();
        }
    }
    if let Ok(v4) = trimmed.parse::<Ipv4Addr>() {
        return v4.to_string();
    }
    trimmed.to_string()
}

fn strip_ipv4_mapped_in_url(raw: &str) -> String {
    let Ok(mut u) = url::Url::parse(raw) else {
        return raw.to_string();
    };
    if let Some(host) = u.host_str() {
        let stripped = host.trim_matches(['[', ']']);
        if let Ok(v6) = stripped.parse::<Ipv6Addr>() {
            if let Some(v4) = v6.to_ipv4_mapped() {
                let _ = u.set_host(Some(&v4.to_string()));
            }
        }
    }
    u.to_string().trim_end_matches('/').to_string()
}

/// Resolve enabled channels visible to a client token (or unauthed LAN HDHR default profile),
/// strictly enforcing `allow_adult_groups` and profile custom channel numbers.
pub async fn load_scoped_channels(
    db: &Database,
    profile_id: Option<&str>,
    allow_adult_groups: bool,
) -> Result<Vec<ScopedChannel>> {
    let groups: HashMap<String, LiveTvChannelGroupRow> = db
        .list_livetv_channel_groups(true, true)
        .await?
        .into_iter()
        .map(|g| (g.id.clone(), g))
        .collect();

    let custom_numbers: HashMap<String, Option<f64>> = if let Some(pid) = profile_id {
        db.list_livetv_channel_profile_items(pid)
            .await?
            .into_iter()
            .map(|it| (it.channel_id, it.custom_number))
            .collect()
    } else {
        HashMap::new()
    };

    let mut out: Vec<ScopedChannel> = Vec::new();
    let mut offset = 0usize;
    const PAGE_SIZE: usize = 500;
    loop {
        let page = db
            .list_livetv_channels_page(LiveTvChannelFilter {
                profile_id: profile_id.map(str::to_string),
                enabled_only: true,
                include_adult: allow_adult_groups,
                include_hidden_groups: false,
                limit: PAGE_SIZE,
                offset,
                ..Default::default()
            })
            .await?;
        let fetched = page.items.len();
        for ch in page.items {
            let group = ch
                .group_id
                .as_deref()
                .and_then(|gid| groups.get(gid))
                .cloned();
            if !allow_adult_groups && group.as_ref().is_some_and(|g| g.is_adult) {
                continue;
            }
            if group.as_ref().is_some_and(|g| g.hidden) {
                continue;
            }
            let eff_num = custom_numbers
                .get(&ch.id)
                .copied()
                .flatten()
                .or(ch.channel_number)
                .unwrap_or_else(|| ch.xc_stream_id.unwrap_or(0) as f64);
            out.push(ScopedChannel {
                channel: ch,
                effective_number: eff_num,
                group,
            });
        }
        offset += fetched;
        if fetched < PAGE_SIZE {
            break;
        }
    }

    out.sort_by(|a, b| {
        a.effective_number
            .total_cmp(&b.effective_number)
            .then_with(|| a.channel.name.cmp(&b.channel.name))
    });
    Ok(out)
}

/// Resolve the effective `LiveTvStreamProfileRow` for `(channel, client_token, channel_profile)`.
pub async fn resolve_effective_stream_profile(
    db: &Database,
    channel: &LiveTvChannelRow,
    token: Option<&LiveTvClientTokenRow>,
    channel_profile: Option<&LiveTvChannelProfileRow>,
) -> Result<LiveTvStreamProfileRow> {
    let candidates = [
        token.and_then(|t| t.stream_profile_id.as_deref()),
        channel.stream_profile_id.as_deref(),
        channel_profile.and_then(|p| p.default_stream_profile_id.as_deref()),
        Some("direct"),
    ];
    for cid in candidates.into_iter().flatten() {
        if let Some(p) = db.get_livetv_stream_profile(cid).await? {
            return Ok(p);
        }
    }
    let all = db.list_livetv_stream_profiles().await?;
    all.into_iter()
        .next()
        .ok_or_else(|| MonarrError::Config("no stream profiles configured".into()))
}

/// Constant-time equality comparison for bearer/Jellyfin secret tokens via SHA-256 digests
/// so neither token content nor token length leaks via early exit.
pub fn ct_eq_bytes(a: &[u8], b: &[u8]) -> bool {
    let da = Sha256::digest(a);
    let db = Sha256::digest(b);
    let mut diff = 0u8;
    for (x, y) in da.iter().zip(db.iter()) {
        diff |= x ^ y;
    }
    std::hint::black_box(diff) == 0
}

/// Resolve a single channel by ID or slug strictly within `(profile_id, allow_adult_groups)`
/// scope. Returns `Ok(None)` when missing, disabled, hidden, adult-blocked, or outside profile.
pub async fn load_authorized_channel_for_token(
    db: &Database,
    channel_id_or_slug: &str,
    profile_id: Option<&str>,
    allow_adult_groups: bool,
) -> Result<Option<LiveTvChannelRow>> {
    if let Some(ch) = db.get_livetv_channel(channel_id_or_slug).await? {
        if !ch.enabled {
            return Ok(None);
        }
        if let Some(pid) = profile_id {
            let allowed = db
                .list_livetv_channel_profile_items(pid)
                .await?
                .into_iter()
                .any(|it| it.channel_id == ch.id);
            if !allowed {
                return Ok(None);
            }
        }
        if let Some(gid) = ch.group_id.as_deref() {
            let groups = db.list_livetv_channel_groups(true, true).await?;
            if let Some(grp) = groups.into_iter().find(|g| g.id == gid) {
                if grp.hidden {
                    return Ok(None);
                }
                if !allow_adult_groups
                    && (grp.is_adult || crate::curation::is_adult_group_name(&grp.name))
                {
                    return Ok(None);
                }
            }
        }
        return Ok(Some(ch));
    }

    let scoped = load_scoped_channels(db, profile_id, allow_adult_groups).await?;
    Ok(scoped
        .into_iter()
        .find(|sc| sc.channel.id == channel_id_or_slug || sc.channel.slug == channel_id_or_slug)
        .map(|sc| sc.channel))
}

pub fn format_channel_number(num: f64) -> String {
    if (num.fract()).abs() < 1e-6 {
        format!("{}", num.round() as i64)
    } else {
        let s = format!("{num:.2}");
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    #[test]
    fn ip_allowed_by_cidrs_and_expiry_fail_closed_on_malformed_values() {
        let loopback = Some(IpAddr::V4(Ipv4Addr::LOCALHOST));
        assert!(ip_allowed_by_cidrs(loopback, "[]"));
        assert!(ip_allowed_by_cidrs(loopback, ""));
        assert!(!ip_allowed_by_cidrs(loopback, "[not-valid-json"));
        assert!(!ip_allowed_by_cidrs(loopback, r#"{"bad":true}"#));
        assert!(!ip_allowed_by_cidrs(loopback, r#"["not-a-cidr"]"#));
        assert!(ip_allowed_by_cidrs(loopback, r#"["127.0.0.0/8"]"#));

        let mut row = LiveTvClientTokenRow {
            id: "tok-1".into(),
            name: "Test".into(),
            user_id: None,
            token_prefix: "ltv_test".into(),
            token_hash: "h".into(),
            xc_username: None,
            xc_password_hash: None,
            profile_id: None,
            stream_profile_id: None,
            max_concurrent_streams: 2,
            allow_hdhr: true,
            allow_xc: true,
            allow_m3u: true,
            allow_vod: true,
            allow_adult_groups: false,
            allowed_cidrs_json: "[]".into(),
            enabled: true,
            expires_at: Some("not-an-rfc3339-timestamp".into()),
            revoked_at: None,
            last_used_at: None,
            last_ip: None,
            created_at: "2025-01-01T00:00:00Z".into(),
        };
        assert!(
            !is_token_active_and_scoped(&row, ClientProtocolScope::M3u, loopback),
            "malformed non-empty expires_at must fail closed"
        );
        row.expires_at = None;
        row.allowed_cidrs_json = "[corrupt".into();
        assert!(
            !is_token_active_and_scoped(&row, ClientProtocolScope::M3u, loopback),
            "corrupt allowed_cidrs_json must fail closed"
        );
    }

    #[test]
    fn normalize_base_url_sanitizes_malicious_host_headers() {
        for bad in [
            "evil.com\" url-tvg=\"x",
            "evil.com/injected",
            "user@evil.com:8787",
            "evil.com?x=1",
            "evil.com#frag",
            "evil.com:0",
            "bad host:8787",
        ] {
            let mut h = HeaderMap::new();
            if let Ok(v) = HeaderValue::from_str(bad) {
                h.insert(axum::http::header::HOST, v);
                assert_eq!(
                    normalize_base_url(None, &h),
                    "http://127.0.0.1:8787",
                    "malicious Host '{bad}' must fall back safely"
                );
            }
            assert!(sanitize_host_header(bad).is_none());
        }
        assert!(sanitize_host_header("evil.com\r\nX-Injected: 1").is_none());
        let mut ok_h = HeaderMap::new();
        ok_h.insert(
            axum::http::header::HOST,
            HeaderValue::from_static("[::ffff:192.168.1.5]:8787"),
        );
        assert_eq!(normalize_base_url(None, &ok_h), "http://192.168.1.5:8787");

        let mut spoofed = ok_h.clone();
        spoofed.insert("x-forwarded-proto", HeaderValue::from_static("https"));
        assert_eq!(
            normalize_base_url(None, &spoofed),
            "http://192.168.1.5:8787",
            "untrusted X-Forwarded-Proto must not poison advertised scheme"
        );
        assert_eq!(
            normalize_base_url_with_proxy(None, &spoofed, true),
            "https://192.168.1.5:8787",
            "verified trusted proxy may advertise https"
        );
    }

    #[test]
    fn unauthorized_response_marks_no_store_and_auth_failed_header() {
        let resp = unauthorized_response("denied");
        assert_eq!(resp.status(), axum::http::StatusCode::UNAUTHORIZED);
        assert_eq!(
            resp.headers()
                .get(axum::http::header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
        assert_eq!(
            resp.headers()
                .get("x-monarr-auth-failed")
                .and_then(|v| v.to_str().ok()),
            Some("1")
        );
    }
}
