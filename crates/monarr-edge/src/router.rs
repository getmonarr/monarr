use crate::error::{EdgeError, Result};
use monarr_core::{EdgeAuthMode, EdgeAuthRule, EdgeConfig, EdgeUpstreamRoute};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use url::Url;

/// Resolved upstream target and policy flags for an incoming HTTP request.
#[derive(Debug, Clone)]
pub struct ResolvedRoute {
    pub name: String,
    pub is_primary: bool,
    pub upstream_base: Url,
    pub upstream_path_and_query: String,
    pub preserve_host: bool,
    pub unbuffered: bool,
    pub auth_mode: EdgeAuthMode,
    pub required_cap1_scope: Option<String>,
    pub has_health_probe: bool,
}

#[derive(Debug, Clone)]
struct CompiledUpstream {
    name: String,
    path_prefix: String,
    host: Option<String>,
    base_url: Url,
    strip_prefix: bool,
    preserve_host: bool,
    has_health_probe: bool,
    unbuffered: bool,
    auth_mode: Option<EdgeAuthMode>,
    required_cap1_scope: Option<String>,
}

/// Host validator, route selector, and auth-policy matcher for `monarr-edge`.
#[derive(Debug, Clone)]
pub struct EdgeRouter {
    primary_base: Url,
    allowed_hosts: Vec<String>,
    upstreams: Vec<CompiledUpstream>,
    default_auth_mode: EdgeAuthMode,
    auth_rules: Vec<EdgeAuthRule>,
}

impl EdgeRouter {
    pub fn new(cfg: &EdgeConfig) -> Result<Self> {
        cfg.validate()?;
        let primary_base = Url::parse(cfg.upstream_url.trim())
            .map_err(|e| EdgeError::Config(format!("invalid primary upstream_url: {e}")))?;

        let mut upstreams = Vec::with_capacity(cfg.upstreams.len());
        for route in &cfg.upstreams {
            upstreams.push(compile_upstream(route)?);
        }
        // Sort host-pinned routes first, then longest trimmed prefix, then name ascending.
        upstreams.sort_by(|a, b| {
            b.host
                .is_some()
                .cmp(&a.host.is_some())
                .then_with(|| {
                    b.path_prefix
                        .trim_end_matches('/')
                        .len()
                        .cmp(&a.path_prefix.trim_end_matches('/').len())
                })
                .then_with(|| a.name.cmp(&b.name))
        });

        let mut auth_rules = cfg.capmail_auth.route_rules.clone();
        auth_rules.sort_by_key(|r| std::cmp::Reverse(r.path_prefix.trim_end_matches('/').len()));

        let allowed_hosts = normalize_allowed_hosts(&cfg.allowed_hosts);

        Ok(Self {
            primary_base,
            allowed_hosts,
            upstreams,
            default_auth_mode: cfg.capmail_auth.default_mode,
            auth_rules,
        })
    }

    /// Validate an incoming HTTP `Host` header against loopback, RFC1918/ULA private IPs,
    /// `.local`/`.localhost`, and configured `allowed_hosts` entries.
    pub fn is_host_allowed(&self, raw_host: &str) -> bool {
        let Some(host) = validate_and_normalize_host(raw_host) else {
            return false;
        };
        is_normalized_host_allowed(&host, &self.allowed_hosts)
    }

    /// Select the target upstream, rewritten URI path/query, unbuffered flag, and auth rule.
    pub fn resolve(&self, raw_host: &str, path: &str, query: Option<&str>) -> ResolvedRoute {
        let host = normalize_host(raw_host);
        let canon_path = canonicalize_request_path(path).unwrap_or_else(|_| path.to_string());

        if let Some(u) = self.upstreams.iter().find(|u| {
            let host_ok = match &u.host {
                Some(h) => !host.is_empty() && h == &host,
                None => true,
            };
            host_ok && path_matches_prefix(&canon_path, &u.path_prefix)
        }) {
            let rewritten_path = if u.strip_prefix {
                strip_path_prefix(&canon_path, &u.path_prefix)
            } else {
                canon_path.clone()
            };
            let upstream_path_and_query = join_base_path(&u.base_url, &rewritten_path, query);
            let (auth_mode, required_cap1_scope) = match u.auth_mode {
                Some(mode) => (mode, u.required_cap1_scope.clone()),
                None => {
                    let (mode, scope) = self.resolve_auth_policy(&canon_path);
                    (mode, u.required_cap1_scope.clone().or(scope))
                }
            };
            return ResolvedRoute {
                name: u.name.clone(),
                is_primary: false,
                upstream_base: u.base_url.clone(),
                upstream_path_and_query,
                preserve_host: u.preserve_host,
                unbuffered: u.unbuffered || is_streaming_path(&canon_path),
                auth_mode,
                required_cap1_scope,
                has_health_probe: u.has_health_probe,
            };
        }

        let upstream_path_and_query = join_base_path(&self.primary_base, &canon_path, query);
        let (auth_mode, required_cap1_scope) = self.resolve_auth_policy(&canon_path);
        ResolvedRoute {
            name: "primary".to_string(),
            is_primary: true,
            upstream_base: self.primary_base.clone(),
            upstream_path_and_query,
            preserve_host: true,
            unbuffered: is_streaming_path(&canon_path),
            auth_mode,
            required_cap1_scope,
            has_health_probe: true,
        }
    }

    fn resolve_auth_policy(&self, path: &str) -> (EdgeAuthMode, Option<String>) {
        if let Some(rule) = self
            .auth_rules
            .iter()
            .find(|r| path_matches_prefix(path, &r.path_prefix))
        {
            return (rule.mode, rule.required_scope.clone());
        }
        (self.default_auth_mode, None)
    }
}

fn compile_upstream(route: &EdgeUpstreamRoute) -> Result<CompiledUpstream> {
    let base_url = Url::parse(route.target_url.trim()).map_err(|e| {
        EdgeError::Config(format!(
            "invalid upstream '{}' URL '{}': {e}",
            route.name, route.target_url
        ))
    })?;
    let host = match &route.host {
        Some(raw) if !raw.trim().is_empty() => {
            let norm = validate_and_normalize_host(raw).ok_or_else(|| {
                EdgeError::Config(format!("invalid upstream '{}' host '{}'", route.name, raw))
            })?;
            Some(norm)
        }
        _ => None,
    };
    Ok(CompiledUpstream {
        name: route.name.clone(),
        path_prefix: route.path_prefix.clone(),
        host,
        base_url,
        strip_prefix: route.strip_prefix,
        preserve_host: route.preserve_host,
        has_health_probe: route.health_path.is_some(),
        unbuffered: route.unbuffered,
        auth_mode: route.auth_mode,
        required_cap1_scope: route.required_cap1_scope.clone(),
    })
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Strictly canonicalize an HTTP request path before routing, auth, caching, or forwarding.
///
/// Rejects non-`/` paths, backslashes, NUL/control bytes, invalid `%XX` escapes,
/// percent-encoded slashes (`%2f`/`%5c`) or dots (`%2e`), and `..` traversal escaping root.
/// Decodes safe RFC 3986 unreserved characters, collapses duplicate `//`, and resolves `.`/`..`.
pub fn canonicalize_request_path(raw: &str) -> std::result::Result<String, &'static str> {
    const HEX_UPPER: &[u8; 16] = b"0123456789ABCDEF";

    if !raw.starts_with('/') {
        return Err("path must start with '/'");
    }

    let bytes = raw.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\\' {
            return Err("backslash in path");
        }
        if b < 0x20 || b == 0x7f {
            return Err("control byte in path");
        }
        if b == b'%' {
            if i + 2 >= bytes.len() {
                return Err("invalid percent encoding");
            }
            let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) else {
                return Err("invalid percent encoding");
            };
            let val = (hi << 4) | lo;
            if val < 0x20 || val == 0x7f {
                return Err("control byte in path");
            }
            if val == b'/' || val == b'\\' {
                return Err("percent-encoded slash");
            }
            if val == b'.' {
                return Err("percent-encoded dot");
            }
            // Decode RFC 3986 unreserved characters so /%6dcp canonicalizes to /mcp
            // while keeping reserved/non-ASCII percent-escapes intact for URI safety.
            if val.is_ascii_alphanumeric() || matches!(val, b'-' | b'_' | b'~') {
                decoded.push(val);
            } else {
                decoded.push(b'%');
                decoded.push(HEX_UPPER[(hi & 0x0f) as usize]);
                decoded.push(HEX_UPPER[(lo & 0x0f) as usize]);
            }
            i += 3;
        } else {
            decoded.push(b);
            i += 1;
        }
    }

    let decoded_str = String::from_utf8(decoded).map_err(|_| "invalid utf-8 in path")?;
    let had_trailing_slash = decoded_str.ends_with('/');
    let mut segments: Vec<&str> = Vec::new();
    for seg in decoded_str.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if segments.pop().is_none() {
                    return Err("path traversal");
                }
            }
            other => segments.push(other),
        }
    }

    if segments.is_empty() {
        return Ok("/".to_string());
    }

    let mut out = String::with_capacity(decoded_str.len());
    for seg in &segments {
        out.push('/');
        out.push_str(seg);
    }
    if had_trailing_slash {
        out.push('/');
    }
    Ok(out)
}

fn parse_valid_port(port_str: &str) -> Option<u16> {
    if port_str.is_empty() || !port_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    port_str.parse::<u16>().ok().filter(|&p| p > 0)
}

/// Strictly validate and normalize an HTTP `Host` header value (returning lowercase host
/// without port, brackets, or trailing dot). Rejects malformed brackets/ports, empty labels,
/// whitespace, control characters, and URL delimiters (`/`, `?`, `\`, `@`, `#`, `%`, `*`).
pub fn validate_and_normalize_host(raw: &str) -> Option<String> {
    if raw.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return None;
    }
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.bytes().any(|b| {
            b.is_ascii_whitespace() || matches!(b, b'/' | b'?' | b'\\' | b'@' | b'#' | b'%' | b'*')
        })
    {
        return None;
    }

    if let Some(rest) = trimmed.strip_prefix('[') {
        let (inner, after) = rest.split_once(']')?;
        let v6: Ipv6Addr = inner.parse().ok()?;
        if !after.is_empty() {
            let port_str = after.strip_prefix(':')?;
            parse_valid_port(port_str)?;
        }
        return Some(v6.to_string());
    }
    if trimmed.contains('[') || trimmed.contains(']') {
        return None;
    }

    let host_part = if let Some((h, port_str)) = trimmed.split_once(':') {
        if h.is_empty() || port_str.contains(':') {
            return None;
        }
        parse_valid_port(port_str)?;
        h
    } else {
        trimmed
    };

    let lower = host_part.to_ascii_lowercase();
    let without_trailing_dot = lower.strip_suffix('.').unwrap_or(&lower);
    if without_trailing_dot.is_empty() || without_trailing_dot.len() > 253 {
        return None;
    }

    if let Ok(v4) = without_trailing_dot.parse::<Ipv4Addr>() {
        return Some(v4.to_string());
    }

    for label in without_trailing_dot.split('.') {
        if label.is_empty() || label.len() > 63 {
            return None;
        }
        let bytes = label.as_bytes();
        if !bytes[0].is_ascii_alphanumeric() || !bytes[bytes.len() - 1].is_ascii_alphanumeric() {
            return None;
        }
        if !bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'-')
        {
            return None;
        }
    }

    Some(without_trailing_dot.to_string())
}

/// Returns `true` ONLY for loopback, RFC 1918 private IPv4 (`10/8`, `172.16/12`, `192.168/16`),
/// and non-metadata IPv6 ULA (`fc00::/7`). Rejects public IPs, CGNAT, and link-local/metadata IPs.
pub fn is_local_or_private_ip(ip: IpAddr) -> bool {
    let canon = monarr_core::net::canonicalize_ip(ip);
    if monarr_core::net::is_link_local_or_metadata_ip(canon) {
        return false;
    }
    match canon {
        IpAddr::V4(v4) => v4.is_loopback() || v4.is_private(),
        IpAddr::V6(v6) => v6.is_loopback() || (v6.segments()[0] & 0xfe00) == 0xfc00,
    }
}

/// Normalize a `Host` header value using [`validate_and_normalize_host`], returning `""` if invalid.
pub fn normalize_host(raw: &str) -> String {
    validate_and_normalize_host(raw).unwrap_or_default()
}

pub(crate) fn normalize_allowed_hosts(raw_hosts: &[String]) -> Vec<String> {
    raw_hosts
        .iter()
        .filter_map(|raw| {
            let trimmed = raw.trim();
            if let Some(suffix) = trimmed.strip_prefix("*.") {
                let norm_suffix = validate_and_normalize_host(suffix)?;
                if norm_suffix.parse::<IpAddr>().is_ok() {
                    return None;
                }
                Some(format!("*.{norm_suffix}"))
            } else if let Ok(v6) = trimmed.parse::<Ipv6Addr>() {
                Some(v6.to_string())
            } else {
                validate_and_normalize_host(trimmed)
            }
        })
        .collect()
}

pub(crate) fn is_normalized_host_allowed(host: &str, allowed_hosts: &[String]) -> bool {
    if host.is_empty() {
        return false;
    }
    if host == "localhost" || host.ends_with(".localhost") || host.ends_with(".local") {
        return true;
    }
    if let Ok(ip) = host.parse::<IpAddr>() {
        if is_local_or_private_ip(ip) {
            return true;
        }
        let canon = monarr_core::net::canonicalize_ip(ip).to_string();
        return allowed_hosts
            .iter()
            .any(|allowed| allowed == host || allowed == &canon);
    }
    allowed_hosts.iter().any(|allowed| {
        if let Some(suffix) = allowed.strip_prefix("*.") {
            host.ends_with(&format!(".{suffix}")) && host.len() > suffix.len() + 1
        } else {
            host == *allowed
        }
    })
}

/// Returns true when canonicalized `path` equals `prefix` or falls cleanly under `prefix/`
/// (matched case-insensitively on ASCII paths).
pub fn path_matches_prefix(path: &str, prefix: &str) -> bool {
    let Ok(canon) = canonicalize_request_path(path) else {
        return false;
    };
    if prefix == "/" {
        return canon.starts_with('/');
    }
    let norm_prefix = prefix.trim_end_matches('/');
    if norm_prefix.is_empty() {
        return canon.starts_with('/');
    }
    if canon.eq_ignore_ascii_case(norm_prefix) {
        return true;
    }
    canon
        .get(..norm_prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(norm_prefix))
        && canon.as_bytes().get(norm_prefix.len()) == Some(&b'/')
}

fn strip_path_prefix(path: &str, prefix: &str) -> String {
    if prefix == "/" {
        return path.to_string();
    }
    let norm_prefix = prefix.trim_end_matches('/');
    if norm_prefix.is_empty() {
        return path.to_string();
    }
    if path
        .get(..norm_prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(norm_prefix))
    {
        let rest = &path[norm_prefix.len()..];
        if rest.is_empty() {
            "/".to_string()
        } else if rest.starts_with('/') {
            rest.to_string()
        } else {
            format!("/{rest}")
        }
    } else {
        "/".to_string()
    }
}

fn join_base_path(base: &Url, path: &str, query: Option<&str>) -> String {
    let base_path = base.path().trim_end_matches('/');
    let req_path = if path.starts_with('/') {
        path.to_string()
    } else {
        format!("/{path}")
    };
    let full_path = if base_path.is_empty() || base_path == "/" {
        req_path
    } else {
        format!("{base_path}{req_path}")
    };
    match query.filter(|q| !q.is_empty()) {
        Some(q) => format!("{full_path}?{q}"),
        None => full_path,
    }
}

/// Returns true for Monarr streaming / WebSocket endpoints that must never be buffered.
pub fn is_streaming_path(path: &str) -> bool {
    let Ok(canon) = canonicalize_request_path(path) else {
        return false;
    };
    let lower = canon.to_ascii_lowercase();
    lower.starts_with("/media/hls/")
        || lower.starts_with("/media/stream/")
        || lower.starts_with("/media/videos/")
        || lower.starts_with("/livetv/")
        || lower.starts_with("/api/v1/livetv/")
        || lower.starts_with("/hdhr/")
        || lower.starts_with("/xc/")
        || lower.starts_with("/ws/")
        || lower == "/ws"
}

/// Returns true for health probe paths that must bypass drain-mode maintenance pages.
pub fn is_probe_bypass_path(path: &str) -> bool {
    let Ok(canon) = canonicalize_request_path(path) else {
        return false;
    };
    matches!(canon.as_str(), "/livez" | "/readyz" | "/healthz")
}

#[cfg(test)]
mod tests {
    use super::*;
    use monarr_core::EdgeCapmailAuthConfig;

    #[test]
    fn canonicalize_request_path_blocks_traversals_and_normalizes_safe_paths() {
        assert_eq!(canonicalize_request_path("/").unwrap(), "/");
        assert_eq!(canonicalize_request_path("///").unwrap(), "/");
        assert_eq!(canonicalize_request_path("//mcp").unwrap(), "/mcp");
        assert_eq!(canonicalize_request_path("/./mcp").unwrap(), "/mcp");
        assert_eq!(canonicalize_request_path("/public/../mcp").unwrap(), "/mcp");
        assert_eq!(canonicalize_request_path("/%6dcp").unwrap(), "/mcp");
        assert_eq!(canonicalize_request_path("/%4d%43%50/").unwrap(), "/MCP/");
        assert_eq!(
            canonicalize_request_path("/media/file%20name.mkv").unwrap(),
            "/media/file%20name.mkv"
        );
        assert_eq!(canonicalize_request_path("/a/b/..").unwrap(), "/a");

        assert!(canonicalize_request_path("").is_err());
        assert!(canonicalize_request_path("*").is_err());
        assert!(canonicalize_request_path("mcp").is_err());
        assert!(canonicalize_request_path("/\\mcp").is_err());
        assert!(canonicalize_request_path("/mcp\0").is_err());
        assert!(canonicalize_request_path("/mcp\r\n").is_err());
        assert!(canonicalize_request_path("/%2").is_err());
        assert!(canonicalize_request_path("/%ZZ").is_err());
        assert!(canonicalize_request_path("/%00mcp").is_err());
        assert!(canonicalize_request_path("/%2fmcp").is_err());
        assert!(canonicalize_request_path("/%2Fmcp").is_err());
        assert!(canonicalize_request_path("/%5cmcp").is_err());
        assert!(canonicalize_request_path("/%2e%2e/mcp").is_err());
        assert_eq!(
            canonicalize_request_path("/../etc/passwd"),
            Err("path traversal")
        );
        assert_eq!(
            canonicalize_request_path("/a/../../b"),
            Err("path traversal")
        );
    }

    #[test]
    fn validate_and_normalize_host_rejects_malformed_and_open_redirect_inputs() {
        assert_eq!(
            validate_and_normalize_host("127.0.0.1:8080").as_deref(),
            Some("127.0.0.1")
        );
        assert_eq!(
            validate_and_normalize_host("[::1]:8443").as_deref(),
            Some("::1")
        );
        assert_eq!(
            validate_and_normalize_host("MONARR.EXAMPLE.COM.:443").as_deref(),
            Some("monarr.example.com")
        );

        for bad in [
            "",
            "evil.com/x.local",
            "evil.com?x.local",
            "evil.com\\x.local",
            "[localhost]evil.com",
            "[::1]evil.com",
            "localhost:badport",
            "localhost:0",
            "localhost:99999",
            "localhost:",
            "monarr..local",
            ".local",
            "example.com..",
            "-bad.local",
            "bad-.local",
            "*.home.arpa",
            "bad host.local",
            "localhost\r\nX-Injected: 1",
        ] {
            assert_eq!(
                validate_and_normalize_host(bad),
                None,
                "expected '{bad}' to be rejected"
            );
            assert_eq!(normalize_host(bad), "");
        }
    }

    #[test]
    fn local_or_private_ip_allows_only_loopback_rfc1918_and_ula() {
        for ok in [
            "127.0.0.1",
            "::1",
            "::ffff:127.0.0.1",
            "10.0.0.1",
            "172.16.5.4",
            "192.168.1.50",
            "::ffff:192.168.1.50",
            "fc00::1",
            "fd12:3456:789a::1",
        ] {
            assert!(
                is_local_or_private_ip(ok.parse().unwrap()),
                "expected {ok} to be allowed"
            );
        }

        for denied in [
            "203.0.113.66",
            "8.8.8.8",
            "1.1.1.1",
            "::ffff:203.0.113.66",
            "169.254.169.254",
            "100.64.0.1",
            "100.100.100.200",
            "0.0.0.0",
            "fe80::1",
            "fd00:ec2::254",
            "2606:4700:4700::1111",
        ] {
            assert!(
                !is_local_or_private_ip(denied.parse().unwrap()),
                "expected {denied} to be rejected"
            );
        }
    }

    #[test]
    fn host_allowlist_handles_loopback_private_ips_local_wildcards_and_blocks_public_ips() {
        let cfg = EdgeConfig {
            allowed_hosts: vec![
                "monarr.example.com".into(),
                "*.home.arpa".into(),
                "198.51.100.42".into(),
            ],
            ..EdgeConfig::default()
        };
        let router = EdgeRouter::new(&cfg).unwrap();

        assert!(router.is_host_allowed("127.0.0.1:8080"));
        assert!(router.is_host_allowed("[::1]:8443"));
        assert!(router.is_host_allowed("192.168.1.10:8080"));
        assert!(router.is_host_allowed("[fd12::1]:8443"));
        assert!(router.is_host_allowed("localhost:8080"));
        assert!(router.is_host_allowed("nas.local"));
        assert!(router.is_host_allowed("MONARR.EXAMPLE.COM:443"));
        assert!(router.is_host_allowed("media.home.arpa"));
        assert!(router.is_host_allowed("198.51.100.42:443"));

        assert!(!router.is_host_allowed("203.0.113.66"));
        assert!(!router.is_host_allowed("169.254.169.254"));
        assert!(!router.is_host_allowed("evil.com/x.local"));
        assert!(!router.is_host_allowed("[localhost]evil.com"));
        assert!(!router.is_host_allowed("localhost:badport"));
        assert!(!router.is_host_allowed("evil.example.org"));
        assert!(!router.is_host_allowed("home.arpa"));
    }

    #[test]
    fn routes_host_pinned_first_longest_prefix_case_insensitive_and_preserve_host() {
        let cfg = EdgeConfig {
            capmail_auth: EdgeCapmailAuthConfig {
                enabled: true,
                trusted_issuer_pubkeys: vec!["AAAA".into()],
                route_rules: vec![EdgeAuthRule {
                    path_prefix: "/mcp/".into(),
                    mode: EdgeAuthMode::RequireCap1,
                    required_scope: Some("edge:mcp".into()),
                }],
                ..EdgeCapmailAuthConfig::default()
            },
            upstreams: vec![
                EdgeUpstreamRoute {
                    name: "aaa-wildcard".into(),
                    path_prefix: "/app".into(),
                    host: None,
                    target_url: "http://127.0.0.1:8082".into(),
                    strip_prefix: false,
                    preserve_host: false,
                    health_path: None,
                    unbuffered: false,
                    auth_mode: Some(EdgeAuthMode::Public),
                    required_cap1_scope: None,
                },
                EdgeUpstreamRoute {
                    name: "zzz-pinned".into(),
                    path_prefix: "/app/".into(),
                    host: Some("admin.local".into()),
                    target_url: "http://127.0.0.1:8083".into(),
                    strip_prefix: false,
                    preserve_host: true,
                    health_path: None,
                    unbuffered: false,
                    auth_mode: Some(EdgeAuthMode::RequireCap1),
                    required_cap1_scope: Some("edge:admin".into()),
                },
                EdgeUpstreamRoute {
                    name: "qbit".into(),
                    path_prefix: "/qbit".into(),
                    host: None,
                    target_url: "http://127.0.0.1:8081".into(),
                    strip_prefix: true,
                    preserve_host: false,
                    health_path: None,
                    unbuffered: false,
                    auth_mode: Some(EdgeAuthMode::RequireCap1),
                    required_cap1_scope: Some("edge:upstream:qbit".into()),
                },
            ],
            ..EdgeConfig::default()
        };

        let router = EdgeRouter::new(&cfg).unwrap();

        // Host-pinned route must beat earlier-named wildcard route of equal prefix length.
        let pinned = router.resolve("admin.local", "/app/settings", None);
        assert_eq!(pinned.name, "zzz-pinned");
        assert!(pinned.preserve_host);
        assert_eq!(pinned.auth_mode, EdgeAuthMode::RequireCap1);

        let wildcard = router.resolve("localhost", "/app/settings", None);
        assert_eq!(wildcard.name, "aaa-wildcard");
        assert!(!wildcard.preserve_host);

        let qbit = router.resolve("localhost", "/QBIT/api/v2/app/version", Some("a=1"));
        assert_eq!(qbit.name, "qbit");
        assert!(!qbit.is_primary);
        assert!(!qbit.preserve_host);
        assert_eq!(qbit.upstream_path_and_query, "/api/v2/app/version?a=1");
        assert_eq!(qbit.auth_mode, EdgeAuthMode::RequireCap1);
        assert_eq!(
            qbit.required_cap1_scope.as_deref(),
            Some("edge:upstream:qbit")
        );

        for bypass in [
            "/mcp",
            "//mcp",
            "/./mcp",
            "/public/../mcp",
            "/%6dcp",
            "/MCP",
        ] {
            let mcp = router.resolve("localhost", bypass, None);
            assert_eq!(mcp.name, "primary");
            assert!(mcp.preserve_host);
            assert_eq!(
                mcp.auth_mode,
                EdgeAuthMode::RequireCap1,
                "bypass '{bypass}' must still require cap1"
            );
            assert_eq!(mcp.required_cap1_scope.as_deref(), Some("edge:mcp"));
        }

        let qbit_lookalike = router.resolve("localhost", "/qbit2/test", None);
        assert_eq!(qbit_lookalike.name, "primary");
    }

    #[test]
    fn streaming_and_probe_bypass_paths_cover_monarr_endpoints() {
        for p in [
            "/media/hls/abc/seg001.m4s",
            "/media/stream/123",
            "/media/Videos/42/stream",
            "/MEDIA/VIDEOS/42/hls/index.m3u8",
            "/livetv/ch1",
            "/api/v1/livetv/ch1/watch",
            "/hdhr/auto/v1",
            "/xc/live/user/pass/1.ts",
            "/ws",
            "/ws/events",
        ] {
            assert!(is_streaming_path(p), "expected '{p}' to be streaming");
        }
        assert!(!is_streaming_path("/assets/app.js"));

        assert!(is_probe_bypass_path("/livez"));
        assert!(is_probe_bypass_path("/readyz"));
        assert!(is_probe_bypass_path("/healthz"));
        assert!(is_probe_bypass_path("//healthz"));
        assert!(!is_probe_bypass_path("/api/v1/status"));
    }
}
