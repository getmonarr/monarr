use monarr_core::config::BtNativeConfig;
use monarr_core::{MonarrError, Result};
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::redirect::Policy as RedirectPolicy;
use reqwest::{Client, Proxy};
use socket2::{Domain, Protocol, SockAddr, Socket, Type};
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::num::NonZeroU32;
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::time::Instant as TokioInstant;
use url::{Host, Url};

const UDP_SOCKET_BUF_BYTES: usize = 4 * 1024 * 1024;
const MAX_SOCKS5_HTTP_REDIRECTS: usize = 5;

/// Snapshot of network-guard interface health for telemetry and interface-flap watchdogs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetGuardStatus {
    pub bind_interface: Option<String>,
    pub interface_index: Option<u32>,
    pub interface_up: bool,
    pub dns_leak_risk: bool,
}

/// Returns `true` when `ip` targets loopback, RFC1918 private, link-local,
/// CGNAT, documentation, multicast, unspecified, NAT64, 6to4, Teredo, Discard,
/// deprecated IPv4-compatible, or reserved address space.
/// IPv4-mapped IPv6 addresses (`::ffff:a.b.c.d`) are canonicalized to IPv4 first.
pub fn is_blocked_public_ip(ip: IpAddr) -> bool {
    match canonical_ip(ip) {
        IpAddr::V4(v4) => is_blocked_v4(v4),
        IpAddr::V6(v6) => {
            let seg = v6.segments();
            let is_unique_local = (seg[0] & 0xfe00) == 0xfc00;
            let is_link_local = (seg[0] & 0xffc0) == 0xfe80;
            let is_site_local = (seg[0] & 0xffc0) == 0xfec0;
            let is_doc = seg[0] == 0x2001 && seg[1] == 0x0db8;
            // NAT64 well-known prefix 64:ff9b::/96 (RFC 6052)
            let is_nat64_wk = seg[0] == 0x0064
                && seg[1] == 0xff9b
                && seg[2] == 0
                && seg[3] == 0
                && seg[4] == 0
                && seg[5] == 0;
            // NAT64 local-use prefix 64:ff9b:1::/48 (RFC 8215)
            let is_nat64_local = seg[0] == 0x0064 && seg[1] == 0xff9b && seg[2] == 0x0001;
            // 6to4 2002::/16 (RFC 3056)
            let is_6to4 = seg[0] == 0x2002;
            // Teredo 2001::/32 (RFC 4380)
            let is_teredo = seg[0] == 0x2001 && seg[1] == 0x0000;
            // Discard-Only 100::/64 (RFC 6666)
            let is_discard = seg[0] == 0x0100 && seg[1] == 0 && seg[2] == 0 && seg[3] == 0;
            // Deprecated IPv4-compatible ::/96 (RFC 4291)
            let is_deprecated_v4_compat = seg[0] == 0
                && seg[1] == 0
                && seg[2] == 0
                && seg[3] == 0
                && seg[4] == 0
                && seg[5] == 0;
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || is_unique_local
                || is_link_local
                || is_site_local
                || is_doc
                || is_nat64_wk
                || is_nat64_local
                || is_6to4
                || is_teredo
                || is_discard
                || is_deprecated_v4_compat
        }
    }
}

/// Returns `true` iff `ip` is a globally routable unicast IPv4 address.
pub fn is_globally_routable_v4(ip: Ipv4Addr) -> bool {
    !is_blocked_v4(ip)
}

/// Returns `true` iff `ip` is a globally routable unicast IPv6 address in `2000::/3`
/// (excluding mapped v4, ULA, link/site-local, doc, NAT64, 6to4, Teredo, Discard, loopback, multicast).
pub fn is_globally_routable_v6(ip: Ipv6Addr) -> bool {
    let seg = ip.segments();
    let in_global_unicast = (seg[0] & 0xe000) == 0x2000;
    in_global_unicast && ip.to_ipv4_mapped().is_none() && !is_blocked_public_ip(IpAddr::V6(ip))
}

/// Returns `true` when `listen_addr` accepts inbound IPv4 peer connections.
pub fn listener_accepts_v4(listen_addr: &str) -> bool {
    match listen_addr.trim().parse::<SocketAddr>() {
        Ok(SocketAddr::V4(_)) => true,
        Ok(SocketAddr::V6(v6)) => v6.ip().is_unspecified(),
        Err(_) => false,
    }
}

/// Returns `true` when `listen_addr` accepts inbound IPv6 peer connections.
pub fn listener_accepts_v6(listen_addr: &str) -> bool {
    matches!(
        listen_addr.trim().parse::<SocketAddr>(),
        Ok(SocketAddr::V6(_))
    )
}

/// Probe a complementary global unicast IP (`IPv6` when connected over `IPv4`, or `IPv4` when connected over `IPv6`)
/// for optional BEP-7 `&ipv6=` / `&ipv4=` hints. Always returns `None` when a proxy is configured or the listener
/// does not accept the complementary family. Uses a kernel-routing-table `connect()` only (zero packets emitted).
pub fn probe_complementary_global_ip(
    connected_is_v6: bool,
    listen_addr: &str,
    bind_interface: Option<&str>,
    proxy_url: Option<&str>,
    override_v4: Option<Ipv4Addr>,
    override_v6: Option<Ipv6Addr>,
) -> Option<IpAddr> {
    if non_empty_opt(proxy_url).is_some() {
        return None;
    }
    if connected_is_v6 {
        if !listener_accepts_v4(listen_addr) {
            return None;
        }
        if let Some(v4) = override_v4 {
            return is_globally_routable_v4(v4).then_some(IpAddr::V4(v4));
        }
        let sock = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)).ok()?;
        if let Some(iface) = non_empty_opt(bind_interface) {
            bind_socket_to_interface(&sock, Domain::IPV4, iface).ok()?;
        }
        let bind_zero: SocketAddr = "0.0.0.0:0".parse().ok()?;
        sock.bind(&SockAddr::from(bind_zero)).ok()?;
        let probe: SocketAddr = "1.1.1.1:80".parse().ok()?;
        sock.connect(&SockAddr::from(probe)).ok()?;
        let local = sock.local_addr().ok()?.as_socket()?;
        match local {
            SocketAddr::V4(v4) if is_globally_routable_v4(*v4.ip()) => Some(IpAddr::V4(*v4.ip())),
            _ => None,
        }
    } else {
        if !listener_accepts_v6(listen_addr) {
            return None;
        }
        if let Some(v6) = override_v6 {
            return is_globally_routable_v6(v6).then_some(IpAddr::V6(v6));
        }
        let sock = Socket::new(Domain::IPV6, Type::DGRAM, Some(Protocol::UDP)).ok()?;
        if let Some(iface) = non_empty_opt(bind_interface) {
            bind_socket_to_interface(&sock, Domain::IPV6, iface).ok()?;
        }
        let bind_zero: SocketAddr = "[::]:0".parse().ok()?;
        sock.bind(&SockAddr::from(bind_zero)).ok()?;
        let probe: SocketAddr = "[2001:4860:4860::8888]:80".parse().ok()?;
        sock.connect(&SockAddr::from(probe)).ok()?;
        let local = sock.local_addr().ok()?.as_socket()?;
        match local {
            SocketAddr::V6(v6) if is_globally_routable_v6(*v6.ip()) => Some(IpAddr::V6(*v6.ip())),
            _ => None,
        }
    }
}

pub fn canonical_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => IpAddr::V6(v6),
        },
        v4 => v4,
    }
}

fn is_blocked_v4(v4: Ipv4Addr) -> bool {
    let o = v4.octets();
    let is_cgnat = o[0] == 100 && (o[1] & 0xc0) == 64;
    let is_benchmark = o[0] == 198 && (o[1] & 0xfe) == 18;
    let is_doc = (o[0] == 192 && o[1] == 0 && o[2] == 2)
        || (o[0] == 198 && o[1] == 51 && o[2] == 100)
        || (o[0] == 203 && o[1] == 0 && o[2] == 113);
    let is_this_net = o[0] == 0;
    let is_reserved = o[0] >= 240;
    v4.is_loopback()
        || v4.is_private()
        || v4.is_link_local()
        || v4.is_unspecified()
        || v4.is_broadcast()
        || v4.is_multicast()
        || is_cgnat
        || is_benchmark
        || is_doc
        || is_this_net
        || is_reserved
}

/// Validate a peer socket address against SSRF / privileged-port rules.
pub fn validate_peer_addr(addr: SocketAddr, ssrf_mitigation: bool) -> Result<()> {
    if addr.port() == 0 || addr.ip().is_unspecified() {
        return Err(MonarrError::Policy(format!(
            "rejected invalid peer address {addr}"
        )));
    }
    if ssrf_mitigation {
        if addr.port() < 1024 {
            return Err(MonarrError::Policy(format!(
                "SSRF guard blocked privileged peer port {addr}"
            )));
        }
        if is_blocked_public_ip(addr.ip()) {
            return Err(MonarrError::Policy(format!(
                "SSRF guard blocked private/loopback/reserved peer {addr}"
            )));
        }
    }
    Ok(())
}

/// Validate an HTTP(S)/UDP tracker or WebSeed URL before contacting it.
pub fn validate_tracker_url(raw_url: &str, ssrf_mitigation: bool) -> Result<Url> {
    let parsed =
        Url::parse(raw_url).map_err(|e| MonarrError::Parse(format!("invalid URL: {e}")))?;
    match parsed.scheme() {
        "http" | "https" | "udp" => {}
        other => {
            return Err(MonarrError::Policy(format!(
                "rejected unsupported tracker/webseed scheme '{other}'"
            )));
        }
    }
    if parsed.port() == Some(0) {
        return Err(MonarrError::Policy("rejected port 0 in URL".into()));
    }
    let host = parsed
        .host()
        .ok_or_else(|| MonarrError::Policy("URL missing host".into()))?;

    if ssrf_mitigation {
        match host {
            Host::Ipv4(v4) => {
                if is_blocked_public_ip(IpAddr::V4(v4)) {
                    return Err(MonarrError::Policy(format!(
                        "SSRF guard blocked private/loopback IPv4 host {v4}"
                    )));
                }
            }
            Host::Ipv6(v6) => {
                if is_blocked_public_ip(IpAddr::V6(v6)) {
                    return Err(MonarrError::Policy(format!(
                        "SSRF guard blocked private/loopback IPv6 host {v6}"
                    )));
                }
            }
            Host::Domain(dom) => {
                let lower = dom.trim_end_matches('.').to_ascii_lowercase();
                if lower == "localhost"
                    || lower.ends_with(".localhost")
                    || lower.ends_with(".local")
                    || lower == "ip6-localhost"
                {
                    return Err(MonarrError::Policy(format!(
                        "SSRF guard blocked local hostname '{dom}'"
                    )));
                }
                if let Ok(ip) = lower.parse::<IpAddr>() {
                    if is_blocked_public_ip(ip) {
                        return Err(MonarrError::Policy(format!(
                            "SSRF guard blocked IP literal host '{dom}'"
                        )));
                    }
                }
            }
        }
    }
    Ok(parsed)
}

/// Filter resolved tracker socket addresses against SSRF policy.
pub fn validate_resolved_tracker_addrs(
    addrs: &[SocketAddr],
    ssrf_mitigation: bool,
) -> Result<Vec<SocketAddr>> {
    let filtered: Vec<SocketAddr> = addrs
        .iter()
        .copied()
        .filter(|a| a.port() > 0 && (!ssrf_mitigation || !is_blocked_public_ip(a.ip())))
        .collect();
    if filtered.is_empty() {
        return Err(MonarrError::Policy(
            "SSRF guard blocked all resolved tracker addresses".into(),
        ));
    }
    Ok(filtered)
}

#[derive(Debug)]
struct SecureTrackerResolver {
    ssrf_mitigation: bool,
    /// Explicitly configured HTTP(S) proxy host (e.g. `gluetun` on Docker LAN) exempt from SSRF IP block.
    proxy_host_bypass: Option<String>,
}

impl Resolve for SecureTrackerResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let ssrf = self.ssrf_mitigation;
        let proxy_bypass = self.proxy_host_bypass.clone();
        Box::pin(async move {
            let host = name.as_str().to_string();
            let bypass_ssrf = proxy_bypass
                .as_deref()
                .is_some_and(|p| p.eq_ignore_ascii_case(host.trim_end_matches('.')));
            let resolved = tokio::net::lookup_host((host.as_str(), 0)).await?;
            let mut safe: Vec<SocketAddr> = resolved
                .filter(|addr| !ssrf || bypass_ssrf || !is_blocked_public_ip(addr.ip()))
                .collect();
            if safe.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("SSRF guard blocked all resolved IPs for '{host}'"),
                )
                .into());
            }
            // Prefer IPv4 addresses ahead of IPv6 on dual-stack hosts without dropping IPv6.
            safe.sort_by_key(|a| if a.is_ipv4() { 0u8 } else { 1u8 });
            let iter: Addrs = Box::new(safe.into_iter());
            Ok(iter)
        })
    }
}

/// Validate a network interface name against `^[A-Za-z0-9][A-Za-z0-9_.-]{0,63}$`
/// (rejecting leading `-` to prevent `ifconfig` flag injection and path traversal).
pub fn validate_interface_name(iface: &str) -> Result<&str> {
    let trimmed = iface.trim();
    let bytes = trimmed.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 {
        return Err(MonarrError::Policy(format!(
            "invalid network interface name '{iface}'"
        )));
    }
    if !bytes[0].is_ascii_alphanumeric() {
        return Err(MonarrError::Policy(format!(
            "invalid network interface name '{iface}': must start with ASCII alphanumeric"
        )));
    }
    if !bytes[1..]
        .iter()
        .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
    {
        return Err(MonarrError::Policy(format!(
            "invalid network interface name '{iface}': contains disallowed characters"
        )));
    }
    Ok(trimmed)
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn is_linux_operstate_usable(state: &str) -> bool {
    matches!(state.trim().to_ascii_lowercase().as_str(), "up" | "unknown")
}

/// Validate a non-empty network interface name and return its kernel interface index
/// without `unsafe` code (`fail-closed`: missing or down interfaces return an error).
pub fn resolve_interface_index(iface: &str) -> Result<NonZeroU32> {
    let trimmed = validate_interface_name(iface)?;

    #[cfg(target_os = "linux")]
    {
        let oper_path = format!("/sys/class/net/{trimmed}/operstate");
        if let Ok(oper_raw) = std::fs::read_to_string(&oper_path) {
            if !is_linux_operstate_usable(&oper_raw) {
                return Err(MonarrError::Network(format!(
                    "VPN kill-switch: bind_interface '{trimmed}' operstate is '{}' (expected up/unknown)",
                    oper_raw.trim()
                )));
            }
        }
        let path = format!("/sys/class/net/{trimmed}/ifindex");
        let raw = std::fs::read_to_string(&path).map_err(|e| {
            MonarrError::Network(format!(
                "VPN kill-switch: bind_interface '{trimmed}' unavailable ({path}: {e})"
            ))
        })?;
        let idx: u32 = raw.trim().parse().map_err(|e| {
            MonarrError::Network(format!("VPN kill-switch: invalid ifindex in '{path}': {e}"))
        })?;
        NonZeroU32::new(idx).ok_or_else(|| {
            MonarrError::Network(format!(
                "VPN kill-switch: bind_interface '{trimmed}' reported index 0"
            ))
        })
    }

    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd"
    ))]
    {
        let out = std::process::Command::new("ifconfig")
            .args(["-v", trimmed])
            .output()
            .map_err(|e| {
                MonarrError::Network(format!(
                    "VPN kill-switch: failed to inspect interface '{trimmed}': {e}"
                ))
            })?;
        if !out.status.success() {
            return Err(MonarrError::Network(format!(
                "VPN kill-switch: bind_interface '{trimmed}' does not exist"
            )));
        }
        let stdout = String::from_utf8_lossy(&out.stdout);
        for tok in stdout.split_whitespace().collect::<Vec<_>>().windows(2) {
            if tok[0] == "index" {
                if let Ok(idx) = tok[1].parse::<u32>() {
                    if let Some(nz) = NonZeroU32::new(idx) {
                        return Ok(nz);
                    }
                }
            }
        }
        Err(MonarrError::Network(format!(
            "VPN kill-switch: could not determine ifindex for '{trimmed}'"
        )))
    }

    #[cfg(not(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd"
    )))]
    {
        Err(MonarrError::Policy(format!(
            "VPN kill-switch: bind_interface '{trimmed}' is unsupported on this OS"
        )))
    }
}

/// Watchdog helper: checks whether `iface`'s kernel `ifindex` changed since `previous_index`
/// (e.g. after a WireGuard/VPN interface recreate) or went down.
/// Returns `Ok(Some(new_index))` if changed, `Ok(None)` if unchanged, or `Err` if unavailable/down.
pub fn check_interface_changed(
    iface: &str,
    previous_index: Option<NonZeroU32>,
) -> Result<Option<NonZeroU32>> {
    let current = resolve_interface_index(iface)?;
    if previous_index != Some(current) {
        Ok(Some(current))
    } else {
        Ok(None)
    }
}

/// Snapshot current interface health and DNS-leak posture for telemetry / watchdogs.
pub fn inspect_net_guard_status(
    bind_interface: Option<&str>,
    proxy_url: Option<&str>,
) -> NetGuardStatus {
    let iface = non_empty_opt(bind_interface).map(str::to_string);
    let has_socks5 = non_empty_opt(proxy_url).is_some_and(is_socks5_proxy);
    match iface {
        Some(name) => match resolve_interface_index(&name) {
            Ok(idx) => NetGuardStatus {
                bind_interface: Some(name),
                interface_index: Some(idx.get()),
                interface_up: true,
                dns_leak_risk: !has_socks5,
            },
            Err(_) => NetGuardStatus {
                bind_interface: Some(name),
                interface_index: None,
                interface_up: false,
                dns_leak_risk: !has_socks5,
            },
        },
        None => NetGuardStatus {
            bind_interface: None,
            interface_index: None,
            interface_up: true,
            dns_leak_risk: false,
        },
    }
}

fn bind_socket_to_interface(sock: &Socket, domain: Domain, iface: &str) -> Result<()> {
    let iface = validate_interface_name(iface)?;
    let idx = resolve_interface_index(iface)?;

    #[cfg(target_os = "linux")]
    {
        let _ = (domain, idx);
        sock.bind_device(Some(iface.as_bytes())).map_err(|e| {
            MonarrError::Network(format!(
                "VPN kill-switch: SO_BINDTODEVICE('{iface}') failed: {e}"
            ))
        })
    }

    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd"
    ))]
    {
        if domain == Domain::IPV6 {
            sock.bind_device_by_index_v6(Some(idx)).map_err(|e| {
                MonarrError::Network(format!(
                    "VPN kill-switch: IPV6_BOUND_IF('{iface}') failed: {e}"
                ))
            })?;
            // On BSD/macOS dual-stack sockets (IPV6_V6ONLY == 0), also bind IP_BOUND_IF
            // so IPv4-mapped peers are pinned to the same interface.
            if !sock.only_v6().unwrap_or(true) {
                let _ = sock.bind_device_by_index_v4(Some(idx));
            }
            Ok(())
        } else {
            sock.bind_device_by_index_v4(Some(idx)).map_err(|e| {
                MonarrError::Network(format!(
                    "VPN kill-switch: IP_BOUND_IF('{iface}') failed: {e}"
                ))
            })
        }
    }

    #[cfg(not(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd"
    )))]
    {
        let _ = (sock, domain, idx);
        Err(MonarrError::Policy(
            "bind_interface is not supported on this platform".into(),
        ))
    }
}

pub fn non_empty_opt(val: Option<&str>) -> Option<&str> {
    val.map(str::trim).filter(|s| !s.is_empty())
}

pub fn is_socks5_proxy(proxy_url: &str) -> bool {
    let lower = proxy_url.trim().to_ascii_lowercase();
    lower.starts_with("socks5://") || lower.starts_with("socks5h://")
}

/// Build the engine HTTP client with DNS-rebinding guard, SSRF redirect guard,
/// and optional interface binding or HTTP(S) proxy.
pub fn build_tracker_http_client(cfg: &BtNativeConfig) -> Result<Client> {
    let ssrf = cfg.ssrf_mitigation;
    let policy_cfg = cfg.clone();
    let redirect_policy = RedirectPolicy::custom(move |attempt| {
        if attempt.previous().len() >= 5 {
            return attempt.error("too many tracker redirects");
        }
        if let Err(err) = validate_tracker_url(attempt.url().as_str(), ssrf) {
            return attempt.error(err.to_string());
        }
        if let Err(err) =
            crate::policy::check_tracker_url_policy(attempt.url().as_str(), &policy_cfg)
        {
            return attempt.error(err.to_string());
        }
        attempt.follow()
    });

    let mut proxy_host_bypass: Option<String> = None;
    let mut http_proxy: Option<Proxy> = None;

    if let Some(proxy_raw) = non_empty_opt(cfg.proxy_url.as_deref()) {
        let parsed = Url::parse(proxy_raw)
            .map_err(|e| MonarrError::Parse(format!("invalid proxy_url '{proxy_raw}': {e}")))?;
        match parsed.scheme() {
            "http" | "https" => {
                proxy_host_bypass = parsed
                    .host_str()
                    .map(|h| h.trim_end_matches('.').to_ascii_lowercase());
                let proxy = Proxy::all(proxy_raw)
                    .map_err(|e| MonarrError::Network(format!("invalid HTTP proxy: {e}")))?;
                http_proxy = Some(proxy);
            }
            "socks5" | "socks5h" => {
                // reqwest is built without the `socks` feature in this workspace;
                // SOCKS5h TCP & HTTP announces are handled by our pure-Rust SOCKS5 connector,
                // while ensuring this reqwest client cannot leak via `no_proxy`.
            }
            other => {
                return Err(MonarrError::Policy(format!(
                    "unsupported proxy scheme '{other}' (expected socks5://, socks5h://, http://, or https://)"
                )));
            }
        }
    }

    let mut builder = Client::builder()
        .user_agent(cfg.user_agent.clone())
        .timeout(Duration::from_secs(cfg.announce_timeout_secs.max(3)))
        .dns_resolver(Arc::new(SecureTrackerResolver {
            ssrf_mitigation: ssrf,
            proxy_host_bypass,
        }))
        .redirect(redirect_policy);

    if let Some(iface) = non_empty_opt(cfg.bind_interface.as_deref()) {
        let _ = resolve_interface_index(iface)?;
        builder = builder.interface(iface);
    }

    if let Some(proxy) = http_proxy {
        builder = builder.proxy(proxy);
    } else {
        // Never silently inherit ambient HTTP_PROXY/HTTPS_PROXY when no explicit
        // HTTP(S) proxy_url is configured (prevents bypassing SecureTrackerResolver / SSRF checks
        // and keeps loopback test trackers deterministic).
        builder = builder.no_proxy();
    }

    builder
        .build()
        .map_err(|e| MonarrError::Network(e.to_string()))
}

/// Bind a nonblocking TCP listener honoring optional `bind_interface` and dual-stack `[::]` listeners.
pub fn bind_tcp_listener(listen_addr: &str, bind_interface: Option<&str>) -> Result<TcpListener> {
    let addr: SocketAddr = listen_addr
        .parse()
        .map_err(|e| MonarrError::Network(format!("invalid listen_addr '{listen_addr}': {e}")))?;
    let domain = Domain::for_address(addr);
    let sock = Socket::new(domain, Type::STREAM, Some(Protocol::TCP))?;
    sock.set_reuse_address(true)?;
    if matches!(addr, SocketAddr::V6(v6) if v6.ip().is_unspecified()) {
        let _ = sock.set_only_v6(false);
    }
    sock.set_nonblocking(true)?;
    if let Some(iface) = non_empty_opt(bind_interface) {
        bind_socket_to_interface(&sock, domain, iface)?;
    }
    sock.bind(&SockAddr::from(addr))?;
    sock.listen(1024)?;
    let std_listener: std::net::TcpListener = sock.into();
    TcpListener::from_std(std_listener).map_err(Into::into)
}

/// Bind a nonblocking UDP socket honoring optional `bind_interface`, best-effort 4 MiB buffers,
/// and dual-stack `[::]` listeners.
pub fn bind_udp_socket(bind_addr: SocketAddr, bind_interface: Option<&str>) -> Result<UdpSocket> {
    let domain = Domain::for_address(bind_addr);
    let sock = Socket::new(domain, Type::DGRAM, Some(Protocol::UDP))?;
    sock.set_reuse_address(true)?;
    // Best-effort 4 MiB socket buffers to prevent kernel microburst drops on shared uTP/DHT sockets.
    let _ = sock.set_recv_buffer_size(UDP_SOCKET_BUF_BYTES);
    let _ = sock.set_send_buffer_size(UDP_SOCKET_BUF_BYTES);
    if matches!(bind_addr, SocketAddr::V6(v6) if v6.ip().is_unspecified()) {
        let _ = sock.set_only_v6(false);
    }
    sock.set_nonblocking(true)?;
    if let Some(iface) = non_empty_opt(bind_interface) {
        bind_socket_to_interface(&sock, domain, iface)?;
    }
    sock.bind(&SockAddr::from(bind_addr))?;
    let std_sock: std::net::UdpSocket = sock.into();
    UdpSocket::from_std(std_sock).map_err(Into::into)
}

/// Connect an outbound TCP stream with SSRF filtering, optional `bind_interface`,
/// and optional fail-closed SOCKS5 proxy.
pub async fn connect_tcp_stream(
    addr: SocketAddr,
    cfg: &BtNativeConfig,
    timeout: Duration,
) -> Result<TcpStream> {
    validate_peer_addr(addr, cfg.ssrf_mitigation)?;
    if let Some(proxy) = non_empty_opt(cfg.proxy_url.as_deref()) {
        if !is_socks5_proxy(proxy) {
            return Err(MonarrError::Policy(
                "peer connections require a socks5:// or socks5h:// proxy_url".into(),
            ));
        }
        return connect_socks5_tcp(proxy, addr, cfg.bind_interface.as_deref(), timeout).await;
    }
    connect_direct_tcp(addr, cfg.bind_interface.as_deref(), timeout).await
}

async fn connect_direct_tcp(
    addr: SocketAddr,
    bind_interface: Option<&str>,
    timeout: Duration,
) -> Result<TcpStream> {
    let Some(iface) = non_empty_opt(bind_interface) else {
        return tokio::time::timeout(timeout, TcpStream::connect(addr))
            .await
            .map_err(|_| MonarrError::Network(format!("TCP connect timeout ({addr})")))?
            .map_err(Into::into);
    };

    let domain = Domain::for_address(addr);
    let sock = Socket::new(domain, Type::STREAM, Some(Protocol::TCP))?;
    sock.set_nonblocking(true)?;
    bind_socket_to_interface(&sock, domain, iface)?;

    match sock.connect(&SockAddr::from(addr)) {
        Ok(()) => {}
        Err(e)
            if e.kind() == io::ErrorKind::WouldBlock
                || matches!(e.raw_os_error(), Some(36 | 115)) => {}
        Err(e) => return Err(e.into()),
    }

    let std_stream: std::net::TcpStream = sock.into();
    let stream = TcpStream::from_std(std_stream)?;
    tokio::time::timeout(timeout, async {
        stream.writable().await?;
        if let Some(err) = stream.take_error()? {
            return Err(err);
        }
        Ok::<(), io::Error>(())
    })
    .await
    .map_err(|_| MonarrError::Network(format!("TCP connect timeout on '{iface}' ({addr})")))??;
    Ok(stream)
}

#[derive(Debug, Clone)]
enum SocksTarget<'a> {
    Socket(SocketAddr),
    Domain(&'a str, u16),
}

pub async fn connect_socks5_tcp(
    proxy_url: &str,
    target: SocketAddr,
    bind_interface: Option<&str>,
    timeout: Duration,
) -> Result<TcpStream> {
    connect_socks5_target(
        proxy_url,
        SocksTarget::Socket(target),
        bind_interface,
        timeout,
    )
    .await
}

async fn connect_socks5_target(
    proxy_url: &str,
    target: SocksTarget<'_>,
    bind_interface: Option<&str>,
    timeout: Duration,
) -> Result<TcpStream> {
    let parsed = Url::parse(proxy_url)
        .map_err(|e| MonarrError::Parse(format!("invalid SOCKS5 URL: {e}")))?;
    if !matches!(parsed.scheme(), "socks5" | "socks5h") {
        return Err(MonarrError::Policy(format!(
            "expected socks5:// or socks5h:// proxy scheme, got '{}'",
            parsed.scheme()
        )));
    }
    let proxy_host = parsed
        .host_str()
        .ok_or_else(|| MonarrError::Parse("SOCKS5 proxy URL missing host".into()))?;
    let proxy_port = parsed.port().unwrap_or(1080);

    let proxy_addrs: Vec<SocketAddr> = match parsed.host() {
        Some(Host::Ipv4(ip)) => vec![SocketAddr::new(IpAddr::V4(ip), proxy_port)],
        Some(Host::Ipv6(ip)) => vec![SocketAddr::new(IpAddr::V6(ip), proxy_port)],
        Some(Host::Domain(dom)) => tokio::net::lookup_host((dom, proxy_port)).await?.collect(),
        None => Vec::new(),
    };
    if proxy_addrs.is_empty() {
        return Err(MonarrError::Network(format!(
            "SOCKS5 proxy '{proxy_host}' resolved to no addresses"
        )));
    }

    let user = if parsed.username().is_empty() {
        None
    } else {
        Some(
            percent_encoding::percent_decode_str(parsed.username())
                .decode_utf8_lossy()
                .into_owned(),
        )
    };
    let pass = parsed
        .password()
        .map(|p| {
            percent_encoding::percent_decode_str(p)
                .decode_utf8_lossy()
                .into_owned()
        })
        .unwrap_or_default();

    let deadline = TokioInstant::now() + timeout;
    tokio::time::timeout_at(deadline, async move {
        let mut connected_stream: Option<TcpStream> = None;
        let mut last_err: Option<MonarrError> = None;
        for proxy_addr in proxy_addrs {
            let rem = deadline.saturating_duration_since(TokioInstant::now());
            if rem.is_zero() {
                break;
            }
            match connect_direct_tcp(proxy_addr, bind_interface, rem).await {
                Ok(s) => {
                    connected_stream = Some(s);
                    break;
                }
                Err(e) => last_err = Some(e),
            }
        }
        let mut stream = match connected_stream {
            Some(s) => s,
            None => {
                return Err(last_err.unwrap_or_else(|| {
                    MonarrError::Network("SOCKS5 proxy connection failed".into())
                }));
            }
        };

        let mut methods = vec![0x00u8];
        if user.is_some() {
            methods.push(0x02);
        }
        let mut greeting = Vec::with_capacity(2 + methods.len());
        greeting.push(0x05);
        greeting.push(methods.len() as u8);
        greeting.extend_from_slice(&methods);
        stream.write_all(&greeting).await?;

        let mut choice = [0u8; 2];
        stream.read_exact(&mut choice).await?;
        if choice[0] != 0x05 {
            return Err(MonarrError::Network(
                "invalid SOCKS5 greeting version".into(),
            ));
        }
        match choice[1] {
            0x00 => {}
            0x02 => {
                let u = user.ok_or_else(|| {
                    MonarrError::Policy("SOCKS5 proxy requested username/password auth".into())
                })?;
                if u.len() > 255 || pass.len() > 255 {
                    return Err(MonarrError::Policy(
                        "SOCKS5 credentials exceed 255 bytes".into(),
                    ));
                }
                let mut auth = Vec::with_capacity(3 + u.len() + pass.len());
                auth.push(0x01);
                auth.push(u.len() as u8);
                auth.extend_from_slice(u.as_bytes());
                auth.push(pass.len() as u8);
                auth.extend_from_slice(pass.as_bytes());
                stream.write_all(&auth).await?;
                let mut auth_resp = [0u8; 2];
                stream.read_exact(&mut auth_resp).await?;
                if auth_resp[1] != 0x00 {
                    return Err(MonarrError::Network(
                        "SOCKS5 authentication rejected".into(),
                    ));
                }
            }
            other => {
                return Err(MonarrError::Network(format!(
                    "SOCKS5 proxy rejected auth methods (code {other:#x})"
                )));
            }
        }

        let mut req = Vec::with_capacity(64);
        req.extend_from_slice(&[0x05, 0x01, 0x00]); // VER=5, CMD=CONNECT, RSV=0
        match target {
            SocksTarget::Socket(SocketAddr::V4(v4)) => {
                req.push(0x01);
                req.extend_from_slice(&v4.ip().octets());
                req.extend_from_slice(&v4.port().to_be_bytes());
            }
            SocksTarget::Socket(SocketAddr::V6(v6)) => {
                req.push(0x04);
                req.extend_from_slice(&v6.ip().octets());
                req.extend_from_slice(&v6.port().to_be_bytes());
            }
            SocksTarget::Domain(dom, port) => {
                if dom.len() > 255 {
                    return Err(MonarrError::Policy(
                        "SOCKS5 target domain exceeds 255 bytes".into(),
                    ));
                }
                req.push(0x03);
                req.push(dom.len() as u8);
                req.extend_from_slice(dom.as_bytes());
                req.extend_from_slice(&port.to_be_bytes());
            }
        }
        stream.write_all(&req).await?;

        let mut hdr = [0u8; 4];
        stream.read_exact(&mut hdr).await?;
        if hdr[0] != 0x05 || hdr[1] != 0x00 {
            return Err(MonarrError::Network(format!(
                "SOCKS5 CONNECT failed (ver={}, rep={:#x})",
                hdr[0], hdr[1]
            )));
        }
        match hdr[3] {
            0x01 => {
                let mut skip = [0u8; 6];
                stream.read_exact(&mut skip).await?;
            }
            0x04 => {
                let mut skip = [0u8; 18];
                stream.read_exact(&mut skip).await?;
            }
            0x03 => {
                let mut len_buf = [0u8; 1];
                stream.read_exact(&mut len_buf).await?;
                let mut skip = vec![0u8; len_buf[0] as usize + 2];
                stream.read_exact(&mut skip).await?;
            }
            atyp => {
                return Err(MonarrError::Network(format!(
                    "SOCKS5 invalid BND.ATYP {atyp:#x}"
                )));
            }
        }
        Ok(stream)
    })
    .await
    .map_err(|_| MonarrError::Network("SOCKS5 connect timed out".into()))?
}

fn cached_tls_client_config() -> Result<Arc<rustls::ClientConfig>> {
    static CONFIG: OnceLock<std::result::Result<Arc<rustls::ClientConfig>, String>> =
        OnceLock::new();
    let res = CONFIG.get_or_init(|| {
        let mut roots = rustls::RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("rustls config error: {e}"))
        .map(|b| Arc::new(b.with_root_certificates(roots).with_no_client_auth()))
    });
    match res {
        Ok(cfg) => Ok(Arc::clone(cfg)),
        Err(msg) => Err(MonarrError::Network(msg.clone())),
    }
}

/// Tunnel a simple HTTP(S) GET request (for HTTP trackers) directly through SOCKS5h
/// so `socks5://` / `socks5h://` proxies never leak DNS or tracker TCP connections.
/// Follows up to 5 HTTP 3xx redirects, validating every hop against SSRF and BTN/strict-whitelist rules.
pub async fn http_get_via_socks5(
    proxy_url: &str,
    raw_url: &str,
    user_agent: &str,
    timeout: Duration,
    bind_interface: Option<&str>,
    ssrf_mitigation: bool,
    max_bytes: usize,
) -> Result<(u16, Vec<u8>)> {
    http_get_via_socks5_with_policy(
        proxy_url,
        raw_url,
        user_agent,
        timeout,
        bind_interface,
        ssrf_mitigation,
        &[],
        max_bytes,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn http_get_via_socks5_with_policy(
    proxy_url: &str,
    raw_url: &str,
    user_agent: &str,
    timeout: Duration,
    bind_interface: Option<&str>,
    ssrf_mitigation: bool,
    approved_private_trackers: &[String],
    max_bytes: usize,
) -> Result<(u16, Vec<u8>)> {
    let cfg = BtNativeConfig {
        ssrf_mitigation,
        approved_private_trackers: approved_private_trackers.to_vec(),
        ..Default::default()
    };
    http_get_via_socks5_with_cfg(
        proxy_url,
        raw_url,
        user_agent,
        timeout,
        bind_interface,
        &cfg,
        max_bytes,
    )
    .await
}

/// Tunnel a simple HTTP(S) GET request (for HTTP trackers) directly through SOCKS5h
/// honoring full `BtNativeConfig` tracker policy (`use_default_strict_whitelist`,
/// `blocked_trackers`, `approved_private_trackers`) and `ssrf_mitigation` across redirects.
pub async fn http_get_via_socks5_with_cfg(
    proxy_url: &str,
    raw_url: &str,
    user_agent: &str,
    timeout: Duration,
    bind_interface: Option<&str>,
    cfg: &BtNativeConfig,
    max_bytes: usize,
) -> Result<(u16, Vec<u8>)> {
    let ssrf_mitigation = cfg.ssrf_mitigation;
    let deadline = TokioInstant::now() + timeout;
    let mut current_url = raw_url.to_string();

    for redirect_count in 0..=MAX_SOCKS5_HTTP_REDIRECTS {
        let parsed = validate_tracker_url(&current_url, ssrf_mitigation)?;
        crate::policy::check_tracker_url_policy(parsed.as_str(), cfg)?;
        let is_https = parsed.scheme() == "https";
        let host = parsed
            .host_str()
            .ok_or_else(|| MonarrError::Parse("HTTP URL missing host".into()))?
            .to_string();
        let port = parsed
            .port_or_known_default()
            .ok_or_else(|| MonarrError::Parse("HTTP URL missing port".into()))?;

        let target = match parsed.host() {
            Some(Host::Ipv4(ip)) => SocksTarget::Socket(SocketAddr::new(IpAddr::V4(ip), port)),
            Some(Host::Ipv6(ip)) => SocksTarget::Socket(SocketAddr::new(IpAddr::V6(ip), port)),
            Some(Host::Domain(dom)) => SocksTarget::Domain(dom, port),
            None => return Err(MonarrError::Parse("HTTP URL missing host".into())),
        };

        let rem = deadline.saturating_duration_since(TokioInstant::now());
        if rem.is_zero() {
            return Err(MonarrError::Network(
                "SOCKS5 HTTP announce timed out".into(),
            ));
        }

        let tcp = connect_socks5_target(proxy_url, target, bind_interface, rem).await?;
        let path_and_query = match parsed.query() {
            Some(q) => format!("{}?{q}", parsed.path()),
            None => parsed.path().to_string(),
        };
        let host_header = match parsed.port() {
            Some(p) => format!("{host}:{p}"),
            None => host.clone(),
        };
        let req_bytes = format!(
            "GET {path_and_query} HTTP/1.1\r\nHost: {host_header}\r\nUser-Agent: {user_agent}\r\nAccept: */*\r\nConnection: close\r\n\r\n"
        );

        let mut raw_resp = Vec::new();
        tokio::time::timeout_at(deadline, async {
            if is_https {
                let config = cached_tls_client_config()?;
                let connector = tokio_rustls::TlsConnector::from(config);
                let sni = rustls::pki_types::ServerName::try_from(host.clone())
                    .map_err(|e| MonarrError::Parse(format!("invalid TLS SNI '{host}': {e}")))?;
                let mut tls = connector
                    .connect(sni, tcp)
                    .await
                    .map_err(|e| MonarrError::Network(format!("TLS over SOCKS5 failed: {e}")))?;
                tls.write_all(req_bytes.as_bytes()).await?;
                tls.flush().await?;
                let mut buf = [0u8; 8192];
                loop {
                    let n = tls.read(&mut buf).await?;
                    if n == 0 {
                        break;
                    }
                    if raw_resp.len().saturating_add(n) > max_bytes.saturating_add(32 * 1024) {
                        return Err(MonarrError::Transfer {
                            backend: "native_bt".into(),
                            message: format!("tracker response exceeded {max_bytes} bytes limit"),
                        });
                    }
                    raw_resp.extend_from_slice(&buf[..n]);
                }
            } else {
                let mut tcp = tcp;
                tcp.write_all(req_bytes.as_bytes()).await?;
                tcp.flush().await?;
                let mut buf = [0u8; 8192];
                loop {
                    let n = tcp.read(&mut buf).await?;
                    if n == 0 {
                        break;
                    }
                    if raw_resp.len().saturating_add(n) > max_bytes.saturating_add(32 * 1024) {
                        return Err(MonarrError::Transfer {
                            backend: "native_bt".into(),
                            message: format!("tracker response exceeded {max_bytes} bytes limit"),
                        });
                    }
                    raw_resp.extend_from_slice(&buf[..n]);
                }
            }
            Ok::<(), MonarrError>(())
        })
        .await
        .map_err(|_| MonarrError::Network("SOCKS5 HTTP announce timed out".into()))??;

        let Some(hdr_end) = raw_resp.windows(4).position(|w| w == b"\r\n\r\n") else {
            return Err(MonarrError::Parse(
                "malformed HTTP response over SOCKS5".into(),
            ));
        };
        let hdr_str = std::str::from_utf8(&raw_resp[..hdr_end])
            .map_err(|_| MonarrError::Parse("non-utf8 HTTP response headers".into()))?;
        let mut lines = hdr_str.lines();
        let status_line = lines.next().unwrap_or_default();
        let status_code: u16 = status_line
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| {
                MonarrError::Parse(format!("invalid HTTP status line: {status_line}"))
            })?;

        let mut is_chunked = false;
        let mut location_hdr: Option<&str> = None;
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                if k.trim().eq_ignore_ascii_case("transfer-encoding")
                    && v.to_ascii_lowercase().contains("chunked")
                {
                    is_chunked = true;
                } else if k.trim().eq_ignore_ascii_case("location") && location_hdr.is_none() {
                    location_hdr = Some(v.trim());
                }
            }
        }

        if matches!(status_code, 301 | 302 | 303 | 307 | 308) {
            if let Some(loc) = location_hdr {
                if redirect_count >= MAX_SOCKS5_HTTP_REDIRECTS {
                    return Err(MonarrError::Network(
                        "too many SOCKS5 tracker redirects".into(),
                    ));
                }
                let next = parsed.join(loc).map_err(|e| {
                    MonarrError::Parse(format!("invalid redirect Location '{loc}': {e}"))
                })?;
                validate_tracker_url(next.as_str(), ssrf_mitigation)?;
                crate::policy::check_tracker_url_policy(next.as_str(), cfg)?;
                current_url = next.to_string();
                continue;
            }
        }

        let body_raw = &raw_resp[hdr_end + 4..];
        let body = if is_chunked {
            decode_http_chunked(body_raw, max_bytes)?
        } else if body_raw.len() > max_bytes {
            return Err(MonarrError::Transfer {
                backend: "native_bt".into(),
                message: format!("tracker announce response exceeds {max_bytes} bytes limit"),
            });
        } else {
            body_raw.to_vec()
        };
        return Ok((status_code, body));
    }

    Err(MonarrError::Network(
        "too many SOCKS5 tracker redirects".into(),
    ))
}

fn decode_http_chunked(raw: &[u8], max_bytes: usize) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < raw.len() {
        let Some(rel) = raw[pos..].windows(2).position(|w| w == b"\r\n") else {
            break;
        };
        let line = std::str::from_utf8(&raw[pos..pos + rel]).unwrap_or_default();
        let hex_len = line.split(';').next().unwrap_or("").trim();
        let chunk_len = usize::from_str_radix(hex_len, 16)
            .map_err(|_| MonarrError::Parse("invalid HTTP chunk size".into()))?;
        pos += rel + 2;
        if chunk_len == 0 {
            break;
        }
        if pos + chunk_len > raw.len() {
            return Err(MonarrError::Parse("truncated HTTP chunk body".into()));
        }
        if out.len().saturating_add(chunk_len) > max_bytes {
            return Err(MonarrError::Transfer {
                backend: "native_bt".into(),
                message: format!("chunked HTTP body exceeds {max_bytes} bytes"),
            });
        }
        out.extend_from_slice(&raw[pos..pos + chunk_len]);
        pos += chunk_len;
        if raw.get(pos..pos + 2) == Some(b"\r\n") {
            pos += 2;
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv6Addr;

    #[test]
    fn ssrf_blocks_private_loopback_cgnat_mapped_and_ports() {
        assert!(is_blocked_public_ip(IpAddr::V4(Ipv4Addr::new(
            127, 0, 0, 1
        ))));
        assert!(is_blocked_public_ip(IpAddr::V4(Ipv4Addr::new(10, 1, 2, 3))));
        assert!(is_blocked_public_ip(IpAddr::V4(Ipv4Addr::new(
            172, 16, 0, 1
        ))));
        assert!(is_blocked_public_ip(IpAddr::V4(Ipv4Addr::new(
            192, 168, 10, 249
        ))));
        assert!(is_blocked_public_ip(IpAddr::V4(Ipv4Addr::new(
            169, 254, 169, 254
        ))));
        assert!(is_blocked_public_ip(IpAddr::V4(Ipv4Addr::new(
            100, 64, 0, 1
        ))));
        assert!(is_blocked_public_ip(IpAddr::V4(Ipv4Addr::new(0, 0, 0, 0))));
        assert!(is_blocked_public_ip(IpAddr::V6(Ipv6Addr::LOCALHOST)));
        assert!(is_blocked_public_ip(IpAddr::V6(
            "::ffff:192.168.1.1".parse().unwrap()
        )));
        assert!(is_blocked_public_ip(IpAddr::V6(
            "::ffff:127.0.0.1".parse().unwrap()
        )));
        assert!(is_blocked_public_ip(IpAddr::V6("fd00::1".parse().unwrap())));
        assert!(is_blocked_public_ip(IpAddr::V6("fe80::1".parse().unwrap())));

        // NAT64, 6to4, Teredo, Discard, deprecated ::/96 must all be blocked.
        assert!(is_blocked_public_ip(IpAddr::V6(
            "64:ff9b::127.0.0.1".parse().unwrap()
        )));
        assert!(is_blocked_public_ip(IpAddr::V6(
            "64:ff9b::169.254.169.254".parse().unwrap()
        )));
        assert!(is_blocked_public_ip(IpAddr::V6(
            "64:ff9b:1::10.0.0.1".parse().unwrap()
        )));
        assert!(is_blocked_public_ip(IpAddr::V6(
            "2002:7f00:1::1".parse().unwrap()
        )));
        assert!(is_blocked_public_ip(IpAddr::V6(
            "2001:0000:4136:e378:8000:63bf:3fff:fdd2".parse().unwrap()
        )));
        assert!(is_blocked_public_ip(IpAddr::V6("100::1".parse().unwrap())));
        assert!(is_blocked_public_ip(IpAddr::V6(
            "::127.0.0.1".parse().unwrap()
        )));

        assert!(!is_blocked_public_ip(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1))));
        assert!(!is_blocked_public_ip(IpAddr::V4(Ipv4Addr::new(
            93, 184, 216, 34
        ))));
        assert!(!is_blocked_public_ip(IpAddr::V6(
            "2606:4700:4700::1111".parse().unwrap()
        )));

        assert!(validate_peer_addr("127.0.0.1:6881".parse().unwrap(), true).is_err());
        assert!(validate_peer_addr("1.1.1.1:80".parse().unwrap(), true).is_err());
        assert!(validate_peer_addr("1.1.1.1:51413".parse().unwrap(), true).is_ok());
        assert!(validate_peer_addr("127.0.0.1:6881".parse().unwrap(), false).is_ok());
    }

    #[test]
    fn tracker_url_validation_allows_https_80_443_and_blocks_private() {
        assert!(validate_tracker_url("https://tracker.opentrackr.org/announce", true).is_ok());
        assert!(validate_tracker_url("http://tracker.example.org:80/announce", true).is_ok());
        assert!(validate_tracker_url("udp://tracker.example.org:6969/announce", true).is_ok());
        assert!(validate_tracker_url("http://127.0.0.1:8080/announce", true).is_err());
        assert!(validate_tracker_url("http://192.168.1.100:8787/announce", true).is_err());
        assert!(validate_tracker_url("http://localhost:8080/announce", true).is_err());
        assert!(validate_tracker_url("http://nas.local/announce", true).is_err());
        assert!(validate_tracker_url("file:///etc/passwd", true).is_err());
        assert!(validate_tracker_url("http://[64:ff9b::127.0.0.1]/announce", true).is_err());
    }

    #[test]
    fn interface_name_validation_rejects_flag_injection_and_operstate_helper() {
        assert!(validate_interface_name("-a").is_err());
        assert!(validate_interface_name("-v").is_err());
        assert!(validate_interface_name("").is_err());
        assert!(validate_interface_name("../eth0").is_err());
        assert!(validate_interface_name("wg0;rm").is_err());
        assert!(validate_interface_name("wg0").is_ok());
        assert!(validate_interface_name("utun3.1-vpn_0").is_ok());
        assert!(resolve_interface_index("-a").is_err());

        assert!(is_linux_operstate_usable("up\n"));
        assert!(is_linux_operstate_usable("unknown\n"));
        assert!(!is_linux_operstate_usable("down\n"));
        assert!(!is_linux_operstate_usable("lowerlayerdown\n"));
    }

    #[test]
    fn missing_bind_interface_fails_closed() {
        assert!(resolve_interface_index("nonexistent_wg99_test").is_err());
        let cfg = BtNativeConfig {
            bind_interface: Some("nonexistent_wg99_test".to_string()),
            ..Default::default()
        };
        assert!(build_tracker_http_client(&cfg).is_err());
        let st = inspect_net_guard_status(Some("nonexistent_wg99_test"), None);
        assert!(!st.interface_up);
        assert!(st.dns_leak_risk);
    }

    #[test]
    fn tls_client_config_is_cached_in_once_lock() {
        let c1 = cached_tls_client_config().unwrap();
        let c2 = cached_tls_client_config().unwrap();
        assert!(Arc::ptr_eq(&c1, &c2));
    }

    #[tokio::test]
    async fn socks5_loopback_connect_relays_traffic() {
        let target_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target_addr = target_listener.local_addr().unwrap();
        let target_task = tokio::spawn(async move {
            let (mut s, _) = target_listener.accept().await.unwrap();
            let mut buf = [0u8; 4];
            s.read_exact(&mut buf).await.unwrap();
            assert_eq!(&buf, b"ping");
            s.write_all(b"pong").await.unwrap();
        });

        let socks_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let socks_addr = socks_listener.local_addr().unwrap();
        let socks_task = tokio::spawn(async move {
            let (mut client, _) = socks_listener.accept().await.unwrap();
            let mut g = [0u8; 3];
            client.read_exact(&mut g).await.unwrap();
            assert_eq!(g[0], 0x05);
            client.write_all(&[0x05, 0x00]).await.unwrap();
            let mut req = [0u8; 10];
            client.read_exact(&mut req).await.unwrap();
            assert_eq!(&req[..4], &[0x05, 0x01, 0x00, 0x01]);
            let ip = Ipv4Addr::new(req[4], req[5], req[6], req[7]);
            let port = u16::from_be_bytes([req[8], req[9]]);
            let mut upstream = TcpStream::connect(SocketAddr::new(IpAddr::V4(ip), port))
                .await
                .unwrap();
            client
                .write_all(&[0x05, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                .await
                .unwrap();
            let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
        });

        let proxy_url = format!("socks5h://{socks_addr}");
        let mut s = connect_socks5_tcp(&proxy_url, target_addr, None, Duration::from_secs(3))
            .await
            .unwrap();
        s.write_all(b"ping").await.unwrap();
        let mut reply = [0u8; 4];
        s.read_exact(&mut reply).await.unwrap();
        assert_eq!(&reply, b"pong");

        let _ = target_task.await;
        socks_task.abort();
    }

    #[tokio::test]
    async fn socks5_http_get_follows_safe_redirect_and_blocks_ssrf_and_btn_redirects() {
        // Mock SOCKS5 server that accepts any CONNECT and routes to a fixed local HTTP handler.
        async fn spawn_mock_socks5_http(
            response_for_req: Arc<dyn Fn(&str) -> String + Send + Sync>,
        ) -> SocketAddr {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                loop {
                    let Ok((mut client, _)) = listener.accept().await else {
                        break;
                    };
                    let handler = Arc::clone(&response_for_req);
                    tokio::spawn(async move {
                        let mut g = [0u8; 3];
                        if client.read_exact(&mut g).await.is_err() {
                            return;
                        }
                        let _ = client.write_all(&[0x05, 0x00]).await;
                        let mut hdr = [0u8; 4];
                        if client.read_exact(&mut hdr).await.is_err() {
                            return;
                        }
                        match hdr[3] {
                            0x01 => {
                                let mut b = [0u8; 6];
                                let _ = client.read_exact(&mut b).await;
                            }
                            0x03 => {
                                let mut l = [0u8; 1];
                                let _ = client.read_exact(&mut l).await;
                                let mut b = vec![0u8; l[0] as usize + 2];
                                let _ = client.read_exact(&mut b).await;
                            }
                            0x04 => {
                                let mut b = [0u8; 18];
                                let _ = client.read_exact(&mut b).await;
                            }
                            _ => return,
                        }
                        let _ = client
                            .write_all(&[0x05, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                            .await;
                        let mut req_buf = [0u8; 1024];
                        let n = client.read(&mut req_buf).await.unwrap_or(0);
                        let req_str = String::from_utf8_lossy(&req_buf[..n]);
                        let resp = handler(&req_str);
                        let _ = client.write_all(resp.as_bytes()).await;
                        let _ = client.shutdown().await;
                    });
                }
            });
            addr
        }

        // 1. Safe redirect: /old -> 302 /new -> 200 OK
        let socks1 = spawn_mock_socks5_http(Arc::new(|req| {
            if req.starts_with("GET /old ") {
                "HTTP/1.1 302 Found\r\nLocation: http://tracker.example.org/new\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
            } else {
                "HTTP/1.1 200 OK\r\nContent-Length: 9\r\nConnection: close\r\n\r\nd2:ok1:1e".to_string()
            }
        }))
        .await;
        let (code, body) = http_get_via_socks5(
            &format!("socks5h://{socks1}"),
            "http://tracker.example.org/old",
            "Monarr/0.1",
            Duration::from_secs(3),
            None,
            true,
            1024,
        )
        .await
        .unwrap();
        assert_eq!(code, 200);
        assert_eq!(body, b"d2:ok1:1e");

        // 2. SSRF redirect to 127.0.0.1 must be blocked.
        let socks2 = spawn_mock_socks5_http(Arc::new(|_| {
            "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:8787/secret\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
        }))
        .await;
        let err = http_get_via_socks5(
            &format!("socks5h://{socks2}"),
            "http://tracker.example.org/announce",
            "Monarr/0.1",
            Duration::from_secs(3),
            None,
            true,
            1024,
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string().contains("SSRF"),
            "expected SSRF block on redirect, got: {err}"
        );

        // 3. BTN strict-whitelist redirect must be blocked even if SSRF is disabled.
        let socks3 = spawn_mock_socks5_http(Arc::new(|_| {
            "HTTP/1.1 302 Found\r\nLocation: https://landof.tv./passkey/announce\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
        }))
        .await;
        let err_btn = http_get_via_socks5(
            &format!("socks5h://{socks3}"),
            "http://tracker.example.org/announce",
            "Monarr/0.1",
            Duration::from_secs(3),
            None,
            false,
            1024,
        )
        .await
        .unwrap_err();
        assert!(
            err_btn.to_string().contains("strict-whitelist"),
            "expected strict-whitelist block on SOCKS5 redirect, got: {err_btn}"
        );
    }

    #[test]
    fn bep7_dual_stack_global_ip_validation_and_proxy_suppression() {
        assert!(BtNativeConfig::default().announce_dual_stack_ip);

        assert!(is_globally_routable_v4("8.8.8.8".parse().unwrap()));
        assert!(!is_globally_routable_v4("127.0.0.1".parse().unwrap()));
        assert!(!is_globally_routable_v4("10.0.0.5".parse().unwrap()));
        assert!(!is_globally_routable_v4("100.64.0.1".parse().unwrap()));
        assert!(!is_globally_routable_v4("169.254.1.1".parse().unwrap()));

        assert!(is_globally_routable_v6(
            "2606:4700:4700::1111".parse().unwrap()
        ));
        assert!(!is_globally_routable_v6("::1".parse().unwrap()));
        assert!(!is_globally_routable_v6("fe80::1".parse().unwrap()));
        assert!(!is_globally_routable_v6("fd00::1".parse().unwrap()));
        assert!(!is_globally_routable_v6("2001:db8::1".parse().unwrap()));
        assert!(!is_globally_routable_v6("::ffff:8.8.8.8".parse().unwrap()));
        assert!(!is_globally_routable_v6(
            "64:ff9b::8.8.8.8".parse().unwrap()
        ));
        assert!(!is_globally_routable_v6(
            "2002:0808:0808::1".parse().unwrap()
        ));
        assert!(!is_globally_routable_v6("4000::1".parse().unwrap()));

        let global_v6: Ipv6Addr = "2606:4700:4700::1111".parse().unwrap();
        // Proxy configured -> always suppressed.
        assert_eq!(
            probe_complementary_global_ip(
                false,
                "[::]:6881",
                None,
                Some("socks5h://127.0.0.1:1080"),
                None,
                Some(global_v6),
            ),
            None
        );
        // IPv4-only listener -> never advertise IPv6.
        assert_eq!(
            probe_complementary_global_ip(false, "0.0.0.0:6881", None, None, None, Some(global_v6)),
            None
        );
        // Non-routable ULA override -> rejected.
        assert_eq!(
            probe_complementary_global_ip(
                false,
                "[::]:6881",
                None,
                None,
                None,
                Some("fd12:3456:789a::1".parse().unwrap()),
            ),
            None
        );
        // Dual-stack listener + global IPv6 override + no proxy -> returned.
        assert_eq!(
            probe_complementary_global_ip(false, "[::]:6881", None, None, None, Some(global_v6)),
            Some(IpAddr::V6(global_v6))
        );
    }

    #[tokio::test]
    async fn tracker_http_client_blocks_redirect_to_strict_whitelist_domain() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf).await;
                let resp = "HTTP/1.1 302 Found\r\nLocation: https://landof.tv./secretpasskey/announce\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let cfg = BtNativeConfig {
            ssrf_mitigation: false,
            approved_private_trackers: Vec::new(),
            ..Default::default()
        };
        let client = build_tracker_http_client(&cfg).unwrap();
        let err = client
            .get(format!("http://{addr}/announce"))
            .send()
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("strict-whitelist") || err.is_redirect(),
            "expected strict-whitelist redirect block, got: {msg}"
        );
    }

    #[tokio::test]
    async fn socks5_http_get_honors_blocked_trackers_and_default_strict_whitelist_toggle() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        async fn spawn_mock_socks5(
            handler: Arc<dyn Fn(&str) -> String + Send + Sync>,
        ) -> SocketAddr {
            let proxy_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let proxy_addr = proxy_listener.local_addr().unwrap();
            tokio::spawn(async move {
                loop {
                    let Ok((mut client, _)) = proxy_listener.accept().await else {
                        break;
                    };
                    let handler = Arc::clone(&handler);
                    tokio::spawn(async move {
                        let mut g = [0u8; 3];
                        if client.read_exact(&mut g).await.is_err() {
                            return;
                        }
                        let _ = client.write_all(&[0x05, 0x00]).await;
                        let mut hdr = [0u8; 4];
                        if client.read_exact(&mut hdr).await.is_err() {
                            return;
                        }
                        match hdr[3] {
                            0x01 => {
                                let mut b = [0u8; 6];
                                let _ = client.read_exact(&mut b).await;
                            }
                            0x03 => {
                                let mut l = [0u8; 1];
                                let _ = client.read_exact(&mut l).await;
                                let mut b = vec![0u8; l[0] as usize + 2];
                                let _ = client.read_exact(&mut b).await;
                            }
                            0x04 => {
                                let mut b = [0u8; 18];
                                let _ = client.read_exact(&mut b).await;
                            }
                            _ => return,
                        }
                        let _ = client
                            .write_all(&[0x05, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                            .await;
                        let mut req_buf = [0u8; 1024];
                        let n = client.read(&mut req_buf).await.unwrap_or(0);
                        let req_str = String::from_utf8_lossy(&req_buf[..n]);
                        let resp = handler(&req_str);
                        let _ = client.write_all(resp.as_bytes()).await;
                        let _ = client.shutdown().await;
                    });
                }
            });
            proxy_addr
        }

        // 1. Redirect to subdomain in blocked_trackers must fail closed.
        let proxy_addr = spawn_mock_socks5(Arc::new(|_| {
            "HTTP/1.1 302 Found\r\nLocation: http://sub.blocked.example./announce\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
        }))
        .await;
        let proxy_url = format!("socks5h://{proxy_addr}");
        let cfg = BtNativeConfig {
            ssrf_mitigation: false,
            use_default_strict_whitelist: false,
            blocked_trackers: vec!["blocked.example".into()],
            ..Default::default()
        };
        let err = http_get_via_socks5_with_cfg(
            &proxy_url,
            "http://public.tracker.example/announce",
            "Monarr/0.1.0",
            Duration::from_secs(3),
            None,
            &cfg,
            64 * 1024,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)), "got: {err:?}");
        assert!(err.to_string().contains("blocked_trackers"), "got: {err}");

        // 2. When use_default_strict_whitelist = false and not in blocked_trackers,
        // redirect to strict-whitelist domain is permitted.
        let proxy_addr_allow = spawn_mock_socks5(Arc::new(|req| {
            if req.starts_with("GET /start ") {
                "HTTP/1.1 302 Found\r\nLocation: http://landof.tv/final\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
            } else {
                "HTTP/1.1 200 OK\r\nContent-Length: 9\r\nConnection: close\r\n\r\nd2:ok1:1e".to_string()
            }
        }))
        .await;
        let allow_cfg = BtNativeConfig {
            ssrf_mitigation: false,
            use_default_strict_whitelist: false,
            blocked_trackers: Vec::new(),
            ..Default::default()
        };
        let (code, body) = http_get_via_socks5_with_cfg(
            &format!("socks5h://{proxy_addr_allow}"),
            "http://public.tracker.example/start",
            "Monarr/0.1.0",
            Duration::from_secs(3),
            None,
            &allow_cfg,
            64 * 1024,
        )
        .await
        .unwrap();
        assert_eq!(code, 200);
        assert_eq!(body, b"d2:ok1:1e");
    }
}
