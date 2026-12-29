use crate::config::BtNativeConfig;
pub use monarr_core::net::{
    canonicalize_ip as canonical_ip, is_globally_routable_v4, is_globally_routable_v6,
    is_link_local_or_metadata_ip, is_non_public_ip as is_blocked_public_ip,
};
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
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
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
                if monarr_core::is_restricted_hostname(dom, monarr_core::IpScopePolicy::PublicOnly)
                {
                    return Err(MonarrError::Policy(format!(
                        "SSRF guard blocked local/metadata hostname '{dom}'"
                    )));
                }
                let lower = dom.trim_end_matches('.').to_ascii_lowercase();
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
            let resolved = tokio::time::timeout(
                Duration::from_secs(4),
                tokio::net::lookup_host((host.as_str(), 0)),
            )
            .await
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("DNS lookup timed out for '{host}'"),
                )
            })??;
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
/// (rejecting leading `-` and excluding path separators).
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

const IFINDEX_POSITIVE_TTL: Duration = Duration::from_secs(5);
const IFINDEX_NEGATIVE_TTL: Duration = Duration::from_secs(1);

type IfIndexCacheEntry = (std::time::Instant, std::result::Result<NonZeroU32, String>);
type IfIndexCacheMap = std::collections::HashMap<String, IfIndexCacheEntry>;

/// TTL cache for kernel network-interface index probes (`5s` positive, `1s` negative)
/// avoiding repeated kernel interface lookups on every dial.
#[derive(Debug, Default)]
pub struct IfIndexCache {
    entries: std::sync::RwLock<IfIndexCacheMap>,
    uncached_probes: std::sync::atomic::AtomicU64,
}

impl IfIndexCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn uncached_probe_count(&self) -> u64 {
        self.uncached_probes
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn invalidate(&self, iface: &str) {
        let trimmed = iface.trim();
        if let Ok(mut g) = self.entries.write() {
            g.remove(trimmed);
        }
    }

    fn get_cached(
        &self,
        iface: &str,
        now: std::time::Instant,
    ) -> Option<std::result::Result<NonZeroU32, String>> {
        let g = self.entries.read().ok()?;
        let (ts, res) = g.get(iface)?;
        let ttl = if res.is_ok() {
            IFINDEX_POSITIVE_TTL
        } else {
            IFINDEX_NEGATIVE_TTL
        };
        if now.saturating_duration_since(*ts) < ttl {
            Some(res.clone())
        } else {
            None
        }
    }

    fn put(
        &self,
        iface: String,
        now: std::time::Instant,
        res: std::result::Result<NonZeroU32, String>,
    ) {
        if let Ok(mut g) = self.entries.write() {
            if g.len() >= 64 {
                g.retain(|_, (ts, r)| {
                    let ttl = if r.is_ok() {
                        IFINDEX_POSITIVE_TTL
                    } else {
                        IFINDEX_NEGATIVE_TTL
                    };
                    now.saturating_duration_since(*ts) < ttl
                });
            }
            g.insert(iface, (now, res));
        }
    }

    pub fn resolve_sync(&self, iface: &str) -> Result<NonZeroU32> {
        let trimmed = validate_interface_name(iface)?;
        if let Some(cached) = self.get_cached(trimmed, std::time::Instant::now()) {
            return cached.map_err(MonarrError::Network);
        }
        self.uncached_probes
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let res = resolve_interface_index_uncached(trimmed).map_err(|e| e.to_string());
        self.put(trimmed.to_string(), std::time::Instant::now(), res.clone());
        res.map_err(MonarrError::Network)
    }

    pub async fn resolve_async(self: &Arc<Self>, iface: &str) -> Result<NonZeroU32> {
        self.resolve_async_with(iface, resolve_interface_index_uncached)
            .await
    }

    pub async fn resolve_async_with<F>(
        self: &Arc<Self>,
        iface: &str,
        probe: F,
    ) -> Result<NonZeroU32>
    where
        F: FnOnce(&str) -> Result<NonZeroU32> + Send + 'static,
    {
        let trimmed = validate_interface_name(iface)?.to_string();
        if let Some(cached) = self.get_cached(&trimmed, std::time::Instant::now()) {
            return cached.map_err(MonarrError::Network);
        }
        let cache = Arc::clone(self);
        let iface_for_task = trimmed.clone();
        let res = tokio::task::spawn_blocking(move || {
            if let Some(cached) = cache.get_cached(&iface_for_task, std::time::Instant::now()) {
                return cached;
            }
            cache
                .uncached_probes
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let probed = probe(&iface_for_task).map_err(|e| e.to_string());
            cache.put(iface_for_task, std::time::Instant::now(), probed.clone());
            probed
        })
        .await
        .map_err(|e| MonarrError::Internal(format!("ifindex probe task failed: {e}")))?;
        res.map_err(MonarrError::Network)
    }
}

pub fn global_ifindex_cache() -> &'static Arc<IfIndexCache> {
    static CACHE: OnceLock<Arc<IfIndexCache>> = OnceLock::new();
    CACHE.get_or_init(|| Arc::new(IfIndexCache::new()))
}

fn resolve_interface_index_uncached(trimmed: &str) -> Result<NonZeroU32> {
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
        use std::net::ToSocketAddrs;
        // A scoped link-local literal asks the OS for a named interface's index
        // without opening a socket. Reject numeric zones, which can succeed for
        // arbitrary indices even when no such device exists. Darwin also returns
        // a zero scope for unknown names, so require a non-zero result.
        if trimmed.bytes().all(|b| b.is_ascii_digit()) {
            return Err(MonarrError::Policy(
                "VPN kill-switch: a numeric scope ID cannot identify a named interface".into(),
            ));
        }
        let scoped = format!("fe80::1%{trimmed}");
        let addresses = (scoped.as_str(), 0).to_socket_addrs().map_err(|e| {
            MonarrError::Network(format!(
                "VPN kill-switch: failed to inspect interface '{trimmed}': {e}"
            ))
        })?;
        let expected = Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1);
        let mut index = None;
        let invalid_scope = || {
            MonarrError::Network(format!(
                "VPN kill-switch: invalid scope for interface '{trimmed}'"
            ))
        };
        for addr in addresses {
            let SocketAddr::V6(addr) = addr else {
                return Err(invalid_scope());
            };
            let scope = NonZeroU32::new(addr.scope_id()).ok_or_else(invalid_scope)?;
            if *addr.ip() != expected || index.replace(scope).is_some_and(|old| old != scope) {
                return Err(invalid_scope());
            }
        }
        index.ok_or_else(invalid_scope)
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

/// Validate a non-empty network interface name and return its kernel interface index
/// without `unsafe` code (`fail-closed`: missing or down interfaces return an error).
pub fn resolve_interface_index(iface: &str) -> Result<NonZeroU32> {
    global_ifindex_cache().resolve_sync(iface)
}

/// Async interface index resolver backed by `IfIndexCache` (5s positive / 1s negative TTL)
/// that offloads cache misses to `tokio::task::spawn_blocking`.
pub async fn resolve_interface_index_async(iface: &str) -> Result<NonZeroU32> {
    global_ifindex_cache().resolve_async(iface).await
}

/// Watchdog helper: checks whether `iface`'s kernel `ifindex` changed since `previous_index`
/// (e.g. after a WireGuard/VPN interface recreate) or went down, refreshing/invalidating `IfIndexCache`.
/// Returns `Ok(Some(new_index))` if changed, `Ok(None)` if unchanged, or `Err` if unavailable/down.
pub fn check_interface_changed(
    iface: &str,
    previous_index: Option<NonZeroU32>,
) -> Result<Option<NonZeroU32>> {
    let trimmed = validate_interface_name(iface)?;
    let cache = global_ifindex_cache();
    cache
        .uncached_probes
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    match resolve_interface_index_uncached(trimmed) {
        Ok(current) => {
            cache.put(trimmed.to_string(), std::time::Instant::now(), Ok(current));
            if previous_index != Some(current) {
                Ok(Some(current))
            } else {
                Ok(None)
            }
        }
        Err(e) => {
            cache.invalidate(trimmed);
            Err(e)
        }
    }
}

/// Async watchdog helper offloading interface index refresh/invalidation to `tokio::task::spawn_blocking`.
pub async fn check_interface_changed_async(
    iface: &str,
    previous_index: Option<NonZeroU32>,
) -> Result<Option<NonZeroU32>> {
    let trimmed = validate_interface_name(iface)?.to_string();
    tokio::task::spawn_blocking(move || check_interface_changed(&trimmed, previous_index))
        .await
        .map_err(|e| MonarrError::Internal(format!("ifindex watchdog task failed: {e}")))?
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

/// Async network-guard telemetry helper offloading interface-index misses to `spawn_blocking`.
pub async fn inspect_net_guard_status_async(
    bind_interface: Option<&str>,
    proxy_url: Option<&str>,
) -> NetGuardStatus {
    let iface = non_empty_opt(bind_interface).map(str::to_string);
    let has_socks5 = non_empty_opt(proxy_url).is_some_and(is_socks5_proxy);
    match iface {
        Some(name) => match resolve_interface_index_async(&name).await {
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

fn bind_socket_to_interface_index(
    sock: &Socket,
    domain: Domain,
    iface: &str,
    idx: NonZeroU32,
) -> Result<()> {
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

fn bind_socket_to_interface(sock: &Socket, domain: Domain, iface: &str) -> Result<()> {
    let iface = validate_interface_name(iface)?;
    let idx = resolve_interface_index(iface)?;
    bind_socket_to_interface_index(sock, domain, iface, idx)
}

/// Validate a configured proxy URL (`http://`, `https://`, `socks5://`, `socks5h://`).
/// Rejects slashless forms (e.g. `socks5h:127.0.0.1:1080`), port `0`, paths, queries, and fragments.
pub fn validate_proxy_url(raw: &str) -> Result<Url> {
    let trimmed = raw.trim();
    let Some((scheme_part, rest)) = trimmed.split_once("://") else {
        return Err(MonarrError::Policy(format!(
            "invalid proxy_url '{}': expected scheme://host[:port]",
            monarr_core::redact_url_secrets(trimmed)
        )));
    };
    if scheme_part.is_empty() || rest.is_empty() {
        return Err(MonarrError::Policy(format!(
            "invalid proxy_url '{}': expected scheme://host[:port]",
            monarr_core::redact_url_secrets(trimmed)
        )));
    }
    let parsed = Url::parse(trimmed).map_err(|e| {
        MonarrError::Parse(format!(
            "invalid proxy_url '{}': {e}",
            monarr_core::redact_url_secrets(trimmed)
        ))
    })?;
    if parsed.cannot_be_a_base() {
        return Err(MonarrError::Policy(format!(
            "invalid proxy_url '{}': URL cannot be a base",
            monarr_core::redact_url_secrets(trimmed)
        )));
    }
    match parsed.scheme() {
        "http" | "https" | "socks5" | "socks5h" => {}
        other => {
            return Err(MonarrError::Policy(format!(
                "unsupported proxy scheme '{other}' (expected socks5://, socks5h://, http://, or https://)"
            )));
        }
    }
    if parsed.host().is_none() || parsed.host_str().is_none_or(str::is_empty) {
        return Err(MonarrError::Policy("proxy_url missing host".into()));
    }
    if parsed.port() == Some(0) {
        return Err(MonarrError::Policy("rejected port 0 in proxy_url".into()));
    }
    if !matches!(parsed.path(), "" | "/") {
        return Err(MonarrError::Policy(
            "proxy_url must not include a path".into(),
        ));
    }
    if parsed.query().is_some() {
        return Err(MonarrError::Policy(
            "proxy_url must not include a query string".into(),
        ));
    }
    if parsed.fragment().is_some() {
        return Err(MonarrError::Policy(
            "proxy_url must not include a fragment".into(),
        ));
    }
    Ok(parsed)
}

pub fn non_empty_opt(val: Option<&str>) -> Option<&str> {
    val.map(str::trim).filter(|s| !s.is_empty())
}

pub fn is_socks5_proxy(proxy_url: &str) -> bool {
    let lower = proxy_url.trim().to_ascii_lowercase();
    lower.starts_with("socks5://") || lower.starts_with("socks5h://")
}

/// Runtime-mutable tracker policy snapshot shared across `NativeBtEngine`,
/// `SwarmCoordinator`, and `reqwest`'s `RedirectPolicy::custom` closure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveTrackerPolicy {
    pub use_default_strict_whitelist: bool,
    pub acknowledge_strict_whitelist_override: bool,
    pub blocked_trackers: Vec<String>,
    pub approved_private_trackers: Vec<String>,
    pub ssrf_mitigation: bool,
}

impl From<&BtNativeConfig> for LiveTrackerPolicy {
    fn from(cfg: &BtNativeConfig) -> Self {
        Self {
            use_default_strict_whitelist: cfg.use_default_strict_whitelist,
            acknowledge_strict_whitelist_override: cfg.acknowledge_strict_whitelist_override,
            blocked_trackers: cfg.blocked_trackers.clone(),
            approved_private_trackers: cfg.approved_private_trackers.clone(),
            ssrf_mitigation: cfg.ssrf_mitigation,
        }
    }
}

/// Build the engine HTTP client with DNS-rebinding guard, live-updated SSRF/tracker
/// redirect guard, and optional interface binding or HTTP(S) proxy.
pub fn build_tracker_http_client_with_live_policy(
    cfg: &BtNativeConfig,
    live_policy: Arc<std::sync::RwLock<LiveTrackerPolicy>>,
) -> Result<Client> {
    let ssrf = cfg.ssrf_mitigation;
    let redirect_policy = RedirectPolicy::custom(move |attempt| {
        if attempt.previous().len() >= 5 {
            return attempt.error("too many tracker redirects");
        }
        let policy = live_policy
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Err(err) = validate_tracker_url(attempt.url().as_str(), policy.ssrf_mitigation) {
            return attempt.error(err.to_string());
        }
        if let Err(err) = crate::policy::check_tracker_url_policy_fields(
            attempt.url().as_str(),
            policy.use_default_strict_whitelist,
            policy.acknowledge_strict_whitelist_override,
            &policy.blocked_trackers,
            &policy.approved_private_trackers,
        ) {
            return attempt.error(err.to_string());
        }
        attempt.follow()
    });

    let mut proxy_host_bypass: Option<String> = None;
    let mut http_proxy: Option<Proxy> = None;

    if let Some(proxy_raw) = non_empty_opt(cfg.proxy_url.as_deref()) {
        let parsed = validate_proxy_url(proxy_raw)?;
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

/// Build the engine HTTP client with DNS-rebinding guard, SSRF redirect guard,
/// and optional interface binding or HTTP(S) proxy.
pub fn build_tracker_http_client(cfg: &BtNativeConfig) -> Result<Client> {
    let live_policy = Arc::new(std::sync::RwLock::new(LiveTrackerPolicy::from(cfg)));
    build_tracker_http_client_with_live_policy(cfg, live_policy)
}

fn configure_tcp_listener_socket(
    addr: SocketAddr,
    bind_interface: Option<&str>,
    idx: Option<NonZeroU32>,
) -> Result<TcpListener> {
    let domain = Domain::for_address(addr);
    let sock = Socket::new(domain, Type::STREAM, Some(Protocol::TCP))?;
    sock.set_reuse_address(true)?;
    if matches!(addr, SocketAddr::V6(v6) if v6.ip().is_unspecified()) {
        let _ = sock.set_only_v6(false);
    }
    sock.set_nonblocking(true)?;
    if let Some(iface) = non_empty_opt(bind_interface) {
        let iface = validate_interface_name(iface)?;
        let idx = match idx {
            Some(i) => i,
            None => resolve_interface_index(iface)?,
        };
        bind_socket_to_interface_index(&sock, domain, iface, idx)?;
    }
    sock.bind(&SockAddr::from(addr))?;
    sock.listen(1024)?;
    let std_listener: std::net::TcpListener = sock.into();
    TcpListener::from_std(std_listener).map_err(Into::into)
}

/// Bind a nonblocking TCP listener honoring optional `bind_interface` and dual-stack `[::]` listeners.
pub fn bind_tcp_listener(listen_addr: &str, bind_interface: Option<&str>) -> Result<TcpListener> {
    let addr: SocketAddr = listen_addr
        .parse()
        .map_err(|e| MonarrError::Network(format!("invalid listen_addr '{listen_addr}': {e}")))?;
    configure_tcp_listener_socket(addr, bind_interface, None)
}

/// Async variant of `bind_tcp_listener` offloading interface-index resolution to `spawn_blocking`.
pub async fn bind_tcp_listener_async(
    listen_addr: &str,
    bind_interface: Option<&str>,
) -> Result<TcpListener> {
    let addr: SocketAddr = listen_addr
        .parse()
        .map_err(|e| MonarrError::Network(format!("invalid listen_addr '{listen_addr}': {e}")))?;
    let idx = if let Some(iface) = non_empty_opt(bind_interface) {
        Some(resolve_interface_index_async(iface).await?)
    } else {
        None
    };
    configure_tcp_listener_socket(addr, bind_interface, idx)
}

fn configure_udp_socket(
    bind_addr: SocketAddr,
    bind_interface: Option<&str>,
    idx: Option<NonZeroU32>,
) -> Result<UdpSocket> {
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
        let iface = validate_interface_name(iface)?;
        let idx = match idx {
            Some(i) => i,
            None => resolve_interface_index(iface)?,
        };
        bind_socket_to_interface_index(&sock, domain, iface, idx)?;
    }
    sock.bind(&SockAddr::from(bind_addr))?;
    let std_sock: std::net::UdpSocket = sock.into();
    UdpSocket::from_std(std_sock).map_err(Into::into)
}

/// Bind a nonblocking UDP socket honoring optional `bind_interface`, best-effort 4 MiB buffers,
/// and dual-stack `[::]` listeners.
pub fn bind_udp_socket(bind_addr: SocketAddr, bind_interface: Option<&str>) -> Result<UdpSocket> {
    configure_udp_socket(bind_addr, bind_interface, None)
}

/// Async variant of `bind_udp_socket` offloading interface-index resolution to `spawn_blocking`.
pub async fn bind_udp_socket_async(
    bind_addr: SocketAddr,
    bind_interface: Option<&str>,
) -> Result<UdpSocket> {
    let idx = if let Some(iface) = non_empty_opt(bind_interface) {
        Some(resolve_interface_index_async(iface).await?)
    } else {
        None
    };
    configure_udp_socket(bind_addr, bind_interface, idx)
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
        return connect_socks5_target_checked(
            proxy,
            SocksTarget::Socket(addr),
            cfg.bind_interface.as_deref(),
            timeout,
            cfg.ssrf_mitigation,
        )
        .await;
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

    let idx = resolve_interface_index_async(iface).await?;
    let domain = Domain::for_address(addr);
    let sock = Socket::new(domain, Type::STREAM, Some(Protocol::TCP))?;
    sock.set_nonblocking(true)?;
    bind_socket_to_interface_index(&sock, domain, iface, idx)?;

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
pub(crate) enum SocksTarget<'a> {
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
    connect_socks5_target_checked(proxy_url, target, bind_interface, timeout, false).await
}

pub(crate) async fn connect_socks5_target_checked(
    proxy_url: &str,
    target: SocksTarget<'_>,
    bind_interface: Option<&str>,
    timeout: Duration,
    ssrf_mitigation: bool,
) -> Result<TcpStream> {
    let parsed = validate_proxy_url(proxy_url)?;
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

    let deadline = TokioInstant::now() + timeout;
    let resolved_target = match target {
        SocksTarget::Socket(sa) => SocksTarget::Socket(sa),
        SocksTarget::Domain(dom, port) if parsed.scheme() == "socks5" => {
            let rem = deadline.saturating_duration_since(TokioInstant::now());
            if rem.is_zero() {
                return Err(MonarrError::Network("SOCKS5 DNS lookup timed out".into()));
            }
            let resolved = tokio::time::timeout(rem, tokio::net::lookup_host((dom, port)))
                .await
                .map_err(|_| MonarrError::Network("SOCKS5 DNS lookup timed out".into()))??;
            let addrs: Vec<SocketAddr> = resolved.collect();
            let mut safe = validate_resolved_tracker_addrs(&addrs, ssrf_mitigation)?;
            safe.sort_by_key(|a| if a.is_ipv4() { 0u8 } else { 1u8 });
            SocksTarget::Socket(safe[0])
        }
        SocksTarget::Domain(dom, port) => SocksTarget::Domain(dom, port),
    };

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
        match resolved_target {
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
        let mut bnd_ip: Option<IpAddr> = None;
        match hdr[3] {
            0x01 => {
                let mut buf = [0u8; 6];
                stream.read_exact(&mut buf).await?;
                bnd_ip = Some(IpAddr::V4(Ipv4Addr::new(buf[0], buf[1], buf[2], buf[3])));
            }
            0x04 => {
                let mut buf = [0u8; 18];
                stream.read_exact(&mut buf).await?;
                let mut octets = [0u8; 16];
                octets.copy_from_slice(&buf[..16]);
                bnd_ip = Some(IpAddr::V6(Ipv6Addr::from(octets)));
            }
            0x03 => {
                let mut len_buf = [0u8; 1];
                stream.read_exact(&mut len_buf).await?;
                let mut body = vec![0u8; len_buf[0] as usize + 2];
                stream.read_exact(&mut body).await?;
                if ssrf_mitigation {
                    if let Ok(dom) = std::str::from_utf8(&body[..len_buf[0] as usize]) {
                        let lower = dom.trim_end_matches('.').to_ascii_lowercase();
                        if let Ok(ip) = lower.parse::<IpAddr>() {
                            bnd_ip = Some(ip);
                        } else if monarr_core::is_restricted_hostname(
                            &lower,
                            monarr_core::IpScopePolicy::PublicOnly,
                        ) {
                            drop(stream);
                            return Err(MonarrError::Policy(
                                "SSRF guard: SOCKS5 proxy connected to blocked loopback/link-local target"
                                    .into(),
                            ));
                        }
                    }
                }
            }
            atyp => {
                return Err(MonarrError::Network(format!(
                    "SOCKS5 invalid BND.ATYP {atyp:#x}"
                )));
            }
        }
        if ssrf_mitigation {
            if let Some(raw_ip) = bnd_ip {
                let canon = canonical_ip(raw_ip);
                if !canon.is_unspecified()
                    && (canon.is_loopback() || is_link_local_or_metadata_ip(canon))
                {
                    drop(stream);
                    return Err(MonarrError::Policy(
                        "SSRF guard: SOCKS5 proxy connected to blocked loopback/link-local target"
                            .into(),
                    ));
                }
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
        // Workspace pins ring to avoid aws-lc-rs C/assembly toolchain in static musl builds.
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        rustls::ClientConfig::builder_with_provider(provider)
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

/// Parsed HTTP response returned by `http_get_via_socks5_with_headers_and_cfg`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Socks5HttpResponse {
    pub status: u16,
    pub body: Vec<u8>,
    pub retry_after_secs: Option<u64>,
}

fn tls_server_name(host: &str) -> Result<rustls::pki_types::ServerName<'static>> {
    let bare = host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host)
        .to_string();
    rustls::pki_types::ServerName::try_from(bare)
        .map_err(|e| MonarrError::Parse(format!("invalid TLS SNI '{host}': {e}")))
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
    let resp = http_get_via_socks5_with_headers_and_cfg(
        proxy_url,
        raw_url,
        user_agent,
        timeout,
        bind_interface,
        cfg,
        max_bytes,
    )
    .await?;
    Ok((resp.status, resp.body))
}

async fn send_and_read_socks5_http<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    req_bytes: &[u8],
    max_bytes: usize,
) -> Result<Vec<u8>> {
    stream.write_all(req_bytes).await?;
    stream.flush().await?;
    let mut raw_resp = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        let n = stream.read(&mut buf).await?;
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
    Ok(raw_resp)
}

/// Tunnel an HTTP(S) GET request directly through `socks5://` or `socks5h://`, returning status,
/// body, and optional numeric `Retry-After` seconds while enforcing SSRF, `BND.ADDR`, and
/// `BtNativeConfig` tracker policy on every redirect hop.
pub async fn http_get_via_socks5_with_headers_and_cfg(
    proxy_url: &str,
    raw_url: &str,
    user_agent: &str,
    timeout: Duration,
    bind_interface: Option<&str>,
    cfg: &BtNativeConfig,
    max_bytes: usize,
) -> Result<Socks5HttpResponse> {
    let parsed_proxy = validate_proxy_url(proxy_url)?;
    if !matches!(parsed_proxy.scheme(), "socks5" | "socks5h") {
        return Err(MonarrError::Policy(format!(
            "expected socks5:// or socks5h:// proxy scheme, got '{}'",
            parsed_proxy.scheme()
        )));
    }
    let resolve_locally = parsed_proxy.scheme() == "socks5";
    let ssrf_mitigation = cfg.ssrf_mitigation;
    let deadline = TokioInstant::now() + timeout;
    let mut current_url = raw_url.to_string();

    for redirect_count in 0..=MAX_SOCKS5_HTTP_REDIRECTS {
        let parsed = validate_tracker_url(&current_url, ssrf_mitigation)?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(MonarrError::Policy(format!(
                "rejected non-HTTP(S) scheme '{}' over SOCKS5",
                parsed.scheme()
            )));
        }
        crate::policy::check_tracker_url_policy(parsed.as_str(), cfg)?;
        let is_https = parsed.scheme() == "https";
        let host = parsed
            .host_str()
            .ok_or_else(|| MonarrError::Parse("HTTP URL missing host".into()))?
            .to_string();
        let port = parsed
            .port_or_known_default()
            .ok_or_else(|| MonarrError::Parse("HTTP URL missing port".into()))?;

        let rem = deadline.saturating_duration_since(TokioInstant::now());
        if rem.is_zero() {
            return Err(MonarrError::Network(
                "SOCKS5 HTTP announce timed out".into(),
            ));
        }

        let target = match parsed.host() {
            Some(Host::Ipv4(ip)) => SocksTarget::Socket(SocketAddr::new(IpAddr::V4(ip), port)),
            Some(Host::Ipv6(ip)) => SocksTarget::Socket(SocketAddr::new(IpAddr::V6(ip), port)),
            Some(Host::Domain(dom)) => {
                if resolve_locally {
                    let resolved = tokio::time::timeout(rem, tokio::net::lookup_host((dom, port)))
                        .await
                        .map_err(|_| {
                            MonarrError::Network("SOCKS5 DNS lookup timed out".into())
                        })??;
                    let addrs: Vec<SocketAddr> = resolved.collect();
                    let mut safe = validate_resolved_tracker_addrs(&addrs, ssrf_mitigation)?;
                    safe.sort_by_key(|a| if a.is_ipv4() { 0u8 } else { 1u8 });
                    SocksTarget::Socket(safe[0])
                } else {
                    SocksTarget::Domain(dom, port)
                }
            }
            None => return Err(MonarrError::Parse("HTTP URL missing host".into())),
        };

        let rem = deadline.saturating_duration_since(TokioInstant::now());
        if rem.is_zero() {
            return Err(MonarrError::Network(
                "SOCKS5 HTTP announce timed out".into(),
            ));
        }

        let tcp =
            connect_socks5_target_checked(proxy_url, target, bind_interface, rem, ssrf_mitigation)
                .await?;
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

        let raw_resp = tokio::time::timeout_at(deadline, async {
            if is_https {
                let config = cached_tls_client_config()?;
                let connector = tokio_rustls::TlsConnector::from(config);
                let sni = tls_server_name(&host)?;
                let mut tls = connector
                    .connect(sni, tcp)
                    .await
                    .map_err(|e| MonarrError::Network(format!("TLS over SOCKS5 failed: {e}")))?;
                send_and_read_socks5_http(&mut tls, req_bytes.as_bytes(), max_bytes).await
            } else {
                let mut tcp = tcp;
                send_and_read_socks5_http(&mut tcp, req_bytes.as_bytes(), max_bytes).await
            }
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
        let mut retry_after_secs: Option<u64> = None;
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                let key = k.trim();
                if key.eq_ignore_ascii_case("transfer-encoding")
                    && v.to_ascii_lowercase().contains("chunked")
                {
                    is_chunked = true;
                } else if key.eq_ignore_ascii_case("location") && location_hdr.is_none() {
                    location_hdr = Some(v.trim());
                } else if key.eq_ignore_ascii_case("retry-after") && retry_after_secs.is_none() {
                    retry_after_secs = v.trim().parse::<u64>().ok();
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
                if !matches!(next.scheme(), "http" | "https") {
                    return Err(MonarrError::Policy(format!(
                        "rejected non-HTTP(S) redirect scheme '{}' over SOCKS5",
                        next.scheme()
                    )));
                }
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
        return Ok(Socks5HttpResponse {
            status: status_code,
            body,
            retry_after_secs,
        });
    }

    Err(MonarrError::Network(
        "too many SOCKS5 tracker redirects".into(),
    ))
}

async fn read_reqwest_body_capped(
    mut resp: reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>> {
    if let Some(len) = resp.content_length() {
        if len > max_bytes as u64 {
            return Err(MonarrError::Transfer {
                backend: "native_bt".into(),
                message: format!("remote URL response exceeds {max_bytes} bytes limit"),
            });
        }
    }
    let initial_cap = resp
        .content_length()
        .and_then(|l| usize::try_from(l).ok())
        .map(|l| l.min(max_bytes))
        .unwrap_or(0);
    let mut raw = Vec::with_capacity(initial_cap);
    while let Some(chunk) = resp.chunk().await.map_err(|e| {
        MonarrError::Network(monarr_core::redact_embedded_urls(
            &e.without_url().to_string(),
        ))
    })? {
        if raw.len().saturating_add(chunk.len()) > max_bytes {
            return Err(MonarrError::Transfer {
                backend: "native_bt".into(),
                message: format!("remote URL response exceeds {max_bytes} bytes limit"),
            });
        }
        raw.extend_from_slice(&chunk);
    }
    Ok(raw)
}

/// Fetch remote `.torrent` bytes honoring `cfg.proxy_url`, `cfg.bind_interface`,
/// `cfg.ssrf_mitigation`, `cfg.use_default_strict_whitelist`, `cfg.blocked_trackers`,
/// `extra_blocked_trackers`, `max_bytes`, and `timeout` across all redirect hops.
pub async fn fetch_url_bytes_guarded(
    raw_url: &str,
    cfg: &BtNativeConfig,
    extra_blocked_trackers: &[String],
    max_bytes: usize,
    timeout: Duration,
) -> Result<Vec<u8>> {
    let mut effective_cfg = cfg.clone();
    for extra in extra_blocked_trackers {
        let trimmed = extra.trim();
        if !trimmed.is_empty()
            && !effective_cfg
                .blocked_trackers
                .iter()
                .any(|existing| existing.eq_ignore_ascii_case(trimmed))
        {
            effective_cfg.blocked_trackers.push(trimmed.to_string());
        }
    }

    let trimmed_url = raw_url.trim();
    let parsed = validate_tracker_url(trimmed_url, effective_cfg.ssrf_mitigation)?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(MonarrError::Policy(format!(
            "unsupported remote URL scheme '{}' (expected http:// or https://)",
            parsed.scheme()
        )));
    }
    crate::policy::check_tracker_url_policy(parsed.as_str(), &effective_cfg)?;

    if let Some(proxy) = non_empty_opt(effective_cfg.proxy_url.as_deref()) {
        let _ = validate_proxy_url(proxy)?;
        if is_socks5_proxy(proxy) {
            let resp = http_get_via_socks5_with_headers_and_cfg(
                proxy,
                parsed.as_str(),
                &effective_cfg.user_agent,
                timeout,
                effective_cfg.bind_interface.as_deref(),
                &effective_cfg,
                max_bytes,
            )
            .await?;
            if !(200..300).contains(&resp.status) {
                return Err(MonarrError::Network(format!(
                    "remote URL returned HTTP {} ({})",
                    resp.status,
                    monarr_core::redact_url_secrets(parsed.as_str())
                )));
            }
            return Ok(resp.body);
        }
    }

    let client = build_tracker_http_client(&effective_cfg)?;
    let resp = client
        .get(parsed.clone())
        .timeout(timeout)
        .send()
        .await
        .map_err(|e| {
            let mut chain = Vec::new();
            let mut cur: Option<&(dyn std::error::Error + 'static)> = std::error::Error::source(&e);
            while let Some(src) = cur {
                chain.push(src.to_string());
                cur = src.source();
            }
            let head = e.without_url().to_string();
            let mut parts = Vec::with_capacity(1 + chain.len());
            parts.push(head);
            parts.extend(chain);
            let full = monarr_core::redact_embedded_urls(&parts.join(": "));
            if full.contains("SSRF guard")
                || full.contains("strict-whitelist")
                || full.contains("blocked_trackers")
                || full.contains("rejected unsupported tracker/webseed scheme")
            {
                MonarrError::Policy(full)
            } else {
                MonarrError::Network(format!(
                    "remote URL fetch failed ({}): {full}",
                    monarr_core::redact_url_secrets(parsed.as_str())
                ))
            }
        })?;

    let final_url = resp.url().as_str().to_string();
    let final_parsed = validate_tracker_url(&final_url, effective_cfg.ssrf_mitigation)?;
    if !matches!(final_parsed.scheme(), "http" | "https") {
        return Err(MonarrError::Policy(format!(
            "unsupported remote redirect scheme '{}' (expected http:// or https://)",
            final_parsed.scheme()
        )));
    }
    crate::policy::check_tracker_url_policy(final_parsed.as_str(), &effective_cfg)?;

    let status = resp.status();
    if !status.is_success() {
        return Err(MonarrError::Network(format!(
            "remote URL returned HTTP {} ({})",
            status.as_u16(),
            monarr_core::redact_url_secrets(&final_url)
        )));
    }
    read_reqwest_body_capped(resp, max_bytes).await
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
        if chunk_len > raw.len().saturating_sub(pos) {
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

        // 2. When use_default_strict_whitelist = false and acknowledge_strict_whitelist_override = true
        // and not in blocked_trackers, redirect to non-BTN strict-whitelist domain (passthepopcorn.me)
        // is permitted, while BTN (landof.tv) remains immutably blocked.
        let proxy_addr_allow = spawn_mock_socks5(Arc::new(|req| {
            if req.starts_with("GET /start-ptp ") {
                "HTTP/1.1 302 Found\r\nLocation: http://passthepopcorn.me/final\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
            } else if req.starts_with("GET /start-btn ") {
                "HTTP/1.1 302 Found\r\nLocation: http://landof.tv/final\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
            } else {
                "HTTP/1.1 200 OK\r\nContent-Length: 9\r\nConnection: close\r\n\r\nd2:ok1:1e".to_string()
            }
        }))
        .await;
        let allow_cfg = BtNativeConfig {
            ssrf_mitigation: false,
            use_default_strict_whitelist: false,
            acknowledge_strict_whitelist_override: true,
            blocked_trackers: Vec::new(),
            ..Default::default()
        };
        let (code, body) = http_get_via_socks5_with_cfg(
            &format!("socks5h://{proxy_addr_allow}"),
            "http://public.tracker.example/start-ptp",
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

        let btn_redir_err = http_get_via_socks5_with_cfg(
            &format!("socks5h://{proxy_addr_allow}"),
            "http://public.tracker.example/start-btn",
            "Monarr/0.1.0",
            Duration::from_secs(3),
            None,
            &allow_cfg,
            64 * 1024,
        )
        .await
        .unwrap_err();
        assert!(matches!(btn_redir_err, MonarrError::Policy(_)));
    }

    #[tokio::test]
    async fn validate_proxy_url_rejects_slashless_and_malformed_and_integrates_in_clients() {
        for ok in [
            "socks5h://127.0.0.1:1080",
            "socks5://127.0.0.1:1080",
            "http://proxy.internal:8080",
            "https://user:pass@proxy.internal:8443/",
            "SOCKS5H://[::1]:1080",
        ] {
            assert!(validate_proxy_url(ok).is_ok(), "expected ok for {ok}");
        }

        for bad in [
            "socks5h:127.0.0.1:1080",
            "socks5:127.0.0.1:1080",
            "http://127.0.0.1:0",
            "socks5h://127.0.0.1:1080/path",
            "socks5h://127.0.0.1:1080?x=1",
            "socks5h://127.0.0.1:1080#frag",
            "ftp://127.0.0.1:21",
            "socks5h://",
            "",
        ] {
            assert!(validate_proxy_url(bad).is_err(), "expected err for {bad}");
        }

        let secret_err = validate_proxy_url("socks5h://user:SUPER_SECRET@127.0.0.1:1080/bad")
            .unwrap_err()
            .to_string();
        assert!(!secret_err.contains("SUPER_SECRET"));

        let slashless_secret_err = validate_proxy_url("socks5h:alice:pw99@127.0.0.1:1080")
            .unwrap_err()
            .to_string();
        assert!(!slashless_secret_err.contains("pw99") && !slashless_secret_err.contains("alice"));

        let cfg = BtNativeConfig {
            proxy_url: Some("socks5h:127.0.0.1:1080".into()),
            ..Default::default()
        };
        assert!(build_tracker_http_client(&cfg).is_err());

        let target: SocketAddr = "1.1.1.1:80".parse().unwrap();
        assert!(connect_socks5_tcp(
            "socks5h:127.0.0.1:1080",
            target,
            None,
            Duration::from_secs(1)
        )
        .await
        .is_err());
    }

    #[tokio::test]
    async fn socks5_vs_socks5h_resolution_and_bnd_addr_ssrf_checks() {
        async fn spawn_socks5_bnd_server(
            bnd_reply: &'static [u8],
            seen_atyp: Arc<std::sync::Mutex<Option<u8>>>,
            http_body: &'static str,
        ) -> SocketAddr {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                loop {
                    let Ok((mut client, _)) = listener.accept().await else {
                        break;
                    };
                    let seen_atyp = Arc::clone(&seen_atyp);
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
                        *seen_atyp.lock().unwrap() = Some(hdr[3]);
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
                        let _ = client.write_all(bnd_reply).await;
                        let mut req_buf = [0u8; 1024];
                        let _ = client.read(&mut req_buf).await;
                        let _ = client.write_all(http_body.as_bytes()).await;
                        let _ = client.shutdown().await;
                    });
                }
            });
            addr
        }

        // 1. socks5:// resolves locally and sends ATYP=0x01/0x04, whereas socks5h:// sends ATYP=0x03.
        let seen_5 = Arc::new(std::sync::Mutex::new(None));
        let ok_http = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok";
        let s5_addr = spawn_socks5_bnd_server(
            &[0x05, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0],
            Arc::clone(&seen_5),
            ok_http,
        )
        .await;
        let mut cfg_no_ssrf = BtNativeConfig {
            ssrf_mitigation: false,
            ..Default::default()
        };
        let r5 = http_get_via_socks5_with_cfg(
            &format!("socks5://{s5_addr}"),
            "http://localhost:8080/announce",
            "Monarr/0.1.0",
            Duration::from_secs(3),
            None,
            &cfg_no_ssrf,
            1024,
        )
        .await
        .unwrap();
        assert_eq!(r5.0, 200);
        assert!(matches!(*seen_5.lock().unwrap(), Some(0x01 | 0x04)));

        *seen_5.lock().unwrap() = None;
        let r5h = http_get_via_socks5_with_cfg(
            &format!("socks5h://{s5_addr}"),
            "http://localhost:8080/announce",
            "Monarr/0.1.0",
            Duration::from_secs(3),
            None,
            &cfg_no_ssrf,
            1024,
        )
        .await
        .unwrap();
        assert_eq!(r5h.0, 200);
        assert_eq!(*seen_5.lock().unwrap(), Some(0x03));

        // socks5:// with ssrf_mitigation=true rejects domain resolving to loopback in connect_socks5_target_checked.
        let err_local = connect_socks5_target_checked(
            &format!("socks5://{s5_addr}"),
            SocksTarget::Domain("localhost", 80),
            None,
            Duration::from_secs(3),
            true,
        )
        .await
        .unwrap_err();
        assert!(matches!(err_local, MonarrError::Policy(_)));

        // 2. BND.ADDR SSRF check: blocks loopback, link-local, metadata, IPv4-mapped loopback; allows RFC1918 & unspecified.
        let blocked_replies: &[&[u8]] = &[
            &[0x05, 0x00, 0x00, 0x01, 127, 0, 0, 1, 0, 80],
            &[0x05, 0x00, 0x00, 0x01, 169, 254, 169, 254, 0, 80],
            &[
                0x05, 0x00, 0x00, 0x04, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 80,
            ],
            &[
                0x05, 0x00, 0x00, 0x04, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff, 127, 0, 0, 1, 0,
                80,
            ],
            &[
                0x05, 0x00, 0x00, 0x04, 0xfe, 0x80, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 80,
            ],
            &[
                0x05, 0x00, 0x00, 0x04, 0xfd, 0x00, 0x0e, 0xc2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x02,
                0x54, 0, 80,
            ],
        ];
        for reply in blocked_replies {
            let srv =
                spawn_socks5_bnd_server(reply, Arc::new(std::sync::Mutex::new(None)), ok_http)
                    .await;
            let err = connect_socks5_target_checked(
                &format!("socks5h://{srv}"),
                SocksTarget::Domain("tracker.example.org", 80),
                None,
                Duration::from_secs(3),
                true,
            )
            .await
            .unwrap_err();
            assert!(
                matches!(err, MonarrError::Policy(_)) && err.to_string().contains("SSRF guard"),
                "expected BND.ADDR SSRF block for {reply:?}, got: {err:?}"
            );
        }

        // RFC1918 and unspecified BND.ADDR must be allowed under ssrf_mitigation=true.
        let allowed_replies: &[&[u8]] = &[
            &[0x05, 0x00, 0x00, 0x01, 192, 168, 1, 50, 0, 80],
            &[0x05, 0x00, 0x00, 0x01, 10, 0, 0, 5, 0, 80],
            &[0x05, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0],
            &[
                0x05, 0x00, 0x00, 0x04, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            ],
        ];
        for reply in allowed_replies {
            let srv =
                spawn_socks5_bnd_server(reply, Arc::new(std::sync::Mutex::new(None)), ok_http)
                    .await;
            let cfg_ssrf = BtNativeConfig {
                ssrf_mitigation: true,
                ..Default::default()
            };
            let res = http_get_via_socks5_with_cfg(
                &format!("socks5h://{srv}"),
                "http://tracker.example.org/announce",
                "Monarr/0.1.0",
                Duration::from_secs(3),
                None,
                &cfg_ssrf,
                1024,
            )
            .await
            .unwrap();
            assert_eq!(res, (200, b"ok".to_vec()));
        }

        // With ssrf_mitigation = false, 127.0.0.1 BND.ADDR is permitted.
        let srv_loop = spawn_socks5_bnd_server(
            &[0x05, 0x00, 0x00, 0x01, 127, 0, 0, 1, 0, 80],
            Arc::new(std::sync::Mutex::new(None)),
            ok_http,
        )
        .await;
        cfg_no_ssrf.ssrf_mitigation = false;
        let res = http_get_via_socks5_with_cfg(
            &format!("socks5h://{srv_loop}"),
            "http://tracker.example.org/announce",
            "Monarr/0.1.0",
            Duration::from_secs(3),
            None,
            &cfg_no_ssrf,
            1024,
        )
        .await
        .unwrap();
        assert_eq!(res, (200, b"ok".to_vec()));
    }

    #[tokio::test]
    async fn socks5_http_headers_ipv6_sni_and_chunked_overflow_guards() {
        // 1. Numeric Retry-After header parsed into Socks5HttpResponse.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let socks_addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut client, _)) = listener.accept().await {
                let mut g = [0u8; 3];
                let _ = client.read_exact(&mut g).await;
                let _ = client.write_all(&[0x05, 0x00]).await;
                let mut hdr = [0u8; 4];
                let _ = client.read_exact(&mut hdr).await;
                if hdr[3] == 0x03 {
                    let mut l = [0u8; 1];
                    let _ = client.read_exact(&mut l).await;
                    let mut b = vec![0u8; l[0] as usize + 2];
                    let _ = client.read_exact(&mut b).await;
                }
                let _ = client
                    .write_all(&[0x05, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                    .await;
                let mut req = [0u8; 512];
                let _ = client.read(&mut req).await;
                let _ = client
                    .write_all(
                        b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 240\r\nContent-Length: 4\r\nConnection: close\r\n\r\nwait",
                    )
                    .await;
                let _ = client.shutdown().await;
            }
        });
        let resp = http_get_via_socks5_with_headers_and_cfg(
            &format!("socks5h://{socks_addr}"),
            "http://tracker.example.org/announce",
            "Monarr/0.1.0",
            Duration::from_secs(3),
            None,
            &BtNativeConfig::default(),
            4096,
        )
        .await
        .unwrap();
        assert_eq!(resp.status, 429);
        assert_eq!(resp.body, b"wait");
        assert_eq!(resp.retry_after_secs, Some(240));

        // 2. IPv6 bracket stripping for TLS ServerName.
        assert!(tls_server_name("[2606:4700:4700::1111]").is_ok());
        assert!(tls_server_name("tracker.example.org").is_ok());

        // 3. Overflow-safe decode_http_chunked.
        assert_eq!(
            decode_http_chunked(b"5\r\nhello\r\n0\r\n\r\n", 64).unwrap(),
            b"hello"
        );
        for huge in [b"ffffffffffffffff\r\nabc".as_slice(), b"ffffffff\r\nabc"] {
            let err = decode_http_chunked(huge, 1024).unwrap_err();
            assert!(matches!(err, MonarrError::Parse(_)));
        }
    }

    #[tokio::test]
    async fn fetch_url_bytes_guarded_enforces_ssrf_policy_proxy_bind_and_cap() {
        use axum::{http::StatusCode, routing::get, Router};

        let app = Router::new()
            .route("/good.torrent", get(|| async { b"d4:info1:xe".to_vec() }))
            .route("/big.torrent", get(|| async { vec![b'a'; 256] }))
            .route(
                "/missing",
                get(|| async { (StatusCode::NOT_FOUND, "nope") }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        // 1. SSRF blocks direct loopback when ssrf_mitigation=true.
        let ssrf_err = fetch_url_bytes_guarded(
            &format!("http://{addr}/good.torrent"),
            &BtNativeConfig::default(),
            &[],
            1024,
            Duration::from_secs(3),
        )
        .await
        .unwrap_err();
        assert!(matches!(ssrf_err, MonarrError::Policy(_)));

        // 2. Unsupported scheme blocked.
        let udp_err = fetch_url_bytes_guarded(
            "udp://tracker.example.org:6969/announce",
            &BtNativeConfig::default(),
            &[],
            1024,
            Duration::from_secs(3),
        )
        .await
        .unwrap_err();
        assert!(matches!(udp_err, MonarrError::Policy(_)));

        // 3. Direct fetch succeeds with ssrf_mitigation=false, enforces max_bytes & HTTP status.
        let open_cfg = BtNativeConfig {
            ssrf_mitigation: false,
            ..Default::default()
        };
        let bytes = fetch_url_bytes_guarded(
            &format!("http://{addr}/good.torrent"),
            &open_cfg,
            &[],
            1024,
            Duration::from_secs(3),
        )
        .await
        .unwrap();
        assert_eq!(bytes, b"d4:info1:xe");

        let big_err = fetch_url_bytes_guarded(
            &format!("http://{addr}/big.torrent"),
            &open_cfg,
            &[],
            64,
            Duration::from_secs(3),
        )
        .await
        .unwrap_err();
        assert!(big_err.to_string().contains("64 bytes limit"));

        assert!(fetch_url_bytes_guarded(
            &format!("http://{addr}/missing"),
            &open_cfg,
            &[],
            1024,
            Duration::from_secs(3),
        )
        .await
        .is_err());

        // 4. extra_blocked_trackers and strict-whitelist enforced.
        let extra_err = fetch_url_bytes_guarded(
            "https://sub.custom-blocked.example/file.torrent",
            &open_cfg,
            &["custom-blocked.example".into()],
            1024,
            Duration::from_secs(3),
        )
        .await
        .unwrap_err();
        assert!(matches!(extra_err, MonarrError::Policy(_)));

        let btn_err = fetch_url_bytes_guarded(
            "https://landof.tv/torrents.php?action=download",
            &open_cfg,
            &[],
            1024,
            Duration::from_secs(3),
        )
        .await
        .unwrap_err();
        assert!(matches!(btn_err, MonarrError::Policy(_)));

        // 5. Missing bind_interface fails closed.
        let bad_iface_cfg = BtNativeConfig {
            ssrf_mitigation: false,
            bind_interface: Some("nonexistent_wg99_test".into()),
            ..Default::default()
        };
        assert!(fetch_url_bytes_guarded(
            &format!("http://{addr}/good.torrent"),
            &bad_iface_cfg,
            &[],
            1024,
            Duration::from_secs(3),
        )
        .await
        .is_err());

        // 6. Slashless proxy_url rejected before network I/O.
        let slashless_cfg = BtNativeConfig {
            ssrf_mitigation: false,
            proxy_url: Some("socks5h:127.0.0.1:1080".into()),
            ..Default::default()
        };
        assert!(fetch_url_bytes_guarded(
            "http://public.example.org/file.torrent",
            &slashless_cfg,
            &[],
            1024,
            Duration::from_secs(3),
        )
        .await
        .is_err());

        // 7. Redirect to loopback blocked when ssrf_mitigation=true via SOCKS5h proxy, and valid fetch works via SOCKS5h.
        let socks_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let socks_addr = socks_listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut client, _)) = socks_listener.accept().await else {
                    break;
                };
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
                    let req = String::from_utf8_lossy(&req_buf[..n]);
                    let resp = if req.starts_with("GET /redir-evil ") {
                        "HTTP/1.1 302 Found\r\nLocation: http://sub.extra-block.example/a.torrent\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    } else if req.starts_with("GET /redir-ssrf ") {
                        "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:9999/a.torrent\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    } else {
                        "HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\nd3:ok1:1ee"
                    };
                    let _ = client.write_all(resp.as_bytes()).await;
                    let _ = client.shutdown().await;
                });
            }
        });

        let socks_cfg = BtNativeConfig {
            ssrf_mitigation: true,
            proxy_url: Some(format!("socks5h://{socks_addr}")),
            ..Default::default()
        };
        let proxied = fetch_url_bytes_guarded(
            "http://public.example.org/file.torrent",
            &socks_cfg,
            &["extra-block.example".into()],
            1024,
            Duration::from_secs(3),
        )
        .await
        .unwrap();
        assert_eq!(proxied, b"d3:ok1:1ee");

        let redir_extra_err = fetch_url_bytes_guarded(
            "http://public.example.org/redir-evil",
            &socks_cfg,
            &["extra-block.example".into()],
            1024,
            Duration::from_secs(3),
        )
        .await
        .unwrap_err();
        assert!(matches!(redir_extra_err, MonarrError::Policy(_)));

        let redir_ssrf_err = fetch_url_bytes_guarded(
            "http://public.example.org/redir-ssrf",
            &socks_cfg,
            &[],
            1024,
            Duration::from_secs(3),
        )
        .await
        .unwrap_err();
        assert!(matches!(redir_ssrf_err, MonarrError::Policy(_)));
    }

    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd"
    ))]
    #[test]
    fn scoped_interface_lookup_requires_a_named_device() {
        assert!(resolve_interface_index_uncached("lo0").is_ok());
        for numeric in ["1", "0001"] {
            assert!(matches!(
                resolve_interface_index_uncached(numeric),
                Err(MonarrError::Policy(_))
            ));
        }
        // A leading digit is legal. A missing device must fail lookup
        // rather than getting treated as the leading numeric scope.
        let mixed = validate_interface_name("1mon_missing0").unwrap();
        assert!(matches!(
            resolve_interface_index_uncached(mixed),
            Err(MonarrError::Network(_))
        ));
        assert!(resolve_interface_index_uncached("monarr_missing0").is_err());
    }

    #[tokio::test]
    async fn ifindex_cache_avoids_per_dial_ifconfig() {
        let cache = Arc::new(IfIndexCache::new());
        let ok_nz = NonZeroU32::new(7).unwrap();

        // Repeated resolves within 5s positive TTL execute only 1 uncached probe.
        for _ in 0..25 {
            let idx = cache
                .resolve_async_with("utun99", move |_| Ok(ok_nz))
                .await
                .unwrap();
            assert_eq!(idx, ok_nz);
        }
        assert_eq!(
            cache.uncached_probe_count(),
            1,
            "positive TTL cache must coalesce 25 dials into 1 uncached probe"
        );

        // Invalidation clears cached entry and triggers a fresh probe.
        cache.invalidate("utun99");
        let ok_nz2 = NonZeroU32::new(8).unwrap();
        let idx2 = cache
            .resolve_async_with("utun99", move |_| Ok(ok_nz2))
            .await
            .unwrap();
        assert_eq!(idx2, ok_nz2);
        assert_eq!(cache.uncached_probe_count(), 2);

        // Negative results are cached for 1s to avoid hammering missing interfaces per dial.
        for _ in 0..10 {
            assert!(cache
                .resolve_async_with("utun_missing0", |_| Err(MonarrError::Network(
                    "missing iface".into()
                )))
                .await
                .is_err());
        }
        assert_eq!(
            cache.uncached_probe_count(),
            3,
            "negative TTL cache must coalesce repeated missing-interface probes"
        );

        // Also exercise real OS loopback resolution + connect_direct_tcp via global IfIndexCache.
        #[cfg(any(
            target_os = "linux",
            target_os = "macos",
            target_os = "ios",
            target_os = "freebsd",
            target_os = "netbsd",
            target_os = "openbsd"
        ))]
        {
            let lo_iface = if cfg!(target_os = "linux") {
                "lo"
            } else {
                "lo0"
            };
            let _ = resolve_interface_index_async(lo_iface).await.unwrap();
            let probes_before = global_ifindex_cache().uncached_probe_count();
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let srv = tokio::spawn(async move {
                for _ in 0..5 {
                    let _ = listener.accept().await;
                }
            });
            for _ in 0..5 {
                let s = connect_direct_tcp(addr, Some(lo_iface), Duration::from_secs(2))
                    .await
                    .unwrap();
                drop(s);
            }
            let _ = srv.await;
            assert_eq!(
                global_ifindex_cache().uncached_probe_count(),
                probes_before,
                "repeated connect_direct_tcp dials must hit IfIndexCache without repeating OS interface lookups"
            );
        }
    }
}
