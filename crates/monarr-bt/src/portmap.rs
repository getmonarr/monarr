use monarr_core::{MonarrError, Result};
use rand::RngCore;
use reqwest::Client;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::net::UdpSocket;
use tokio::task::JoinHandle;
use tokio::time::Instant as TokioInstant;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info};
use url::Url;

const NATPMP_PORT: u16 = 5351;
const UPNP_MULTICAST_ADDR: &str = "239.255.255.250:1900";
const LEASE_SECS: u32 = 3600;
const RENEW_INTERVAL_SECS: u64 = 1800;
const REDISCOVERY_RETRY_SECS: u64 = 60;
const MAX_UPNP_XML_BYTES: usize = 64 * 1024;
const MAX_UPNP_SOAP_RESP_BYTES: usize = 8 * 1024;
const PCP_VERSION: u8 = 2;
const PCP_OPCODE_MAP: u8 = 1;
const PCP_PROTO_TCP: u8 = 6;
const PCP_PROTO_UDP: u8 = 17;

/// Active NAT port-mapping protocol selected by preference order (PCP -> NAT-PMP -> UPnP).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PortMapProtocol {
    None,
    Pcp,
    NatPmp,
    Upnp,
}

/// Snapshot of port-mapping state exposed for telemetry and diagnostics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortMapStatus {
    pub protocol: PortMapProtocol,
    pub active: bool,
    pub external_port: Option<u16>,
    pub external_ip: Option<IpAddr>,
    pub lease_secs: Option<u32>,
    pub last_error: Option<String>,
}

impl Default for PortMapStatus {
    fn default() -> Self {
        Self {
            protocol: PortMapProtocol::None,
            active: false,
            external_port: None,
            external_ip: None,
            lease_secs: None,
            last_error: None,
        }
    }
}

/// Handle to a running port-mapping loop allowing status snapshots and clean shutdown flush.
pub struct PortMapHandle {
    status: Arc<RwLock<PortMapStatus>>,
    join: Option<JoinHandle<()>>,
}

impl PortMapHandle {
    pub fn status(&self) -> PortMapStatus {
        self.status.read().map(|g| g.clone()).unwrap_or_default()
    }

    pub fn shared_status(&self) -> Arc<RwLock<PortMapStatus>> {
        Arc::clone(&self.status)
    }

    /// Await the background loop so port-mapping deletion requests flush cleanly before exit.
    pub async fn shutdown(mut self) {
        if let Some(j) = self.join.take() {
            let _ = tokio::time::timeout(Duration::from_secs(4), j).await;
        }
    }
}

/// Compute renewal interval honoring `min(granted_lifetime / 2, 1800s)` with a 1s floor.
pub fn compute_renewal_interval(granted_lifetime_secs: u32) -> Duration {
    let half = u64::from(granted_lifetime_secs / 2);
    Duration::from_secs(half.clamp(1, RENEW_INTERVAL_SECS))
}

/// Encode an RFC 6887 PCP MAP request (60 bytes).
pub fn encode_pcp_map_request(
    client_ip: IpAddr,
    nonce: [u8; 12],
    protocol: u8,
    internal_port: u16,
    suggested_external_port: u16,
    lifetime_secs: u32,
) -> [u8; 60] {
    let mut pkt = [0u8; 60];
    pkt[0] = PCP_VERSION;
    pkt[1] = PCP_OPCODE_MAP; // R=0, opcode=MAP(1)
                             // bytes 2..4 reserved = 0
    pkt[4..8].copy_from_slice(&lifetime_secs.to_be_bytes());
    let client_v6 = match client_ip {
        IpAddr::V4(v4) => v4.to_ipv6_mapped(),
        IpAddr::V6(v6) => v6,
    };
    pkt[8..24].copy_from_slice(&client_v6.octets());
    pkt[24..36].copy_from_slice(&nonce);
    pkt[36] = protocol;
    // bytes 37..40 reserved = 0
    pkt[40..42].copy_from_slice(&internal_port.to_be_bytes());
    pkt[42..44].copy_from_slice(&suggested_external_port.to_be_bytes());
    // Suggested external IP: ::ffff:0.0.0.0 for IPv4, :: for IPv6
    let suggested_ip = match client_ip {
        IpAddr::V4(_) => Ipv4Addr::UNSPECIFIED.to_ipv6_mapped(),
        IpAddr::V6(_) => Ipv6Addr::UNSPECIFIED,
    };
    pkt[44..60].copy_from_slice(&suggested_ip.octets());
    pkt
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PcpMapResponse {
    pub result_code: u8,
    pub lifetime_secs: u32,
    pub epoch_time: u32,
    pub nonce: [u8; 12],
    pub protocol: u8,
    pub internal_port: u16,
    pub external_port: u16,
    pub external_ip: IpAddr,
}

/// Decode an RFC 6887 PCP MAP response (60 bytes).
pub fn decode_pcp_map_response(raw: &[u8]) -> Result<PcpMapResponse> {
    if raw.len() < 60 {
        return Err(MonarrError::Parse("truncated PCP MAP response".into()));
    }
    if raw[0] != PCP_VERSION {
        return Err(MonarrError::Parse("unsupported PCP version".into()));
    }
    if raw[1] != (0x80 | PCP_OPCODE_MAP) {
        return Err(MonarrError::Parse(
            "unexpected PCP opcode in response".into(),
        ));
    }
    let mut nonce = [0u8; 12];
    nonce.copy_from_slice(&raw[24..36]);
    let mut ip_octets = [0u8; 16];
    ip_octets.copy_from_slice(&raw[44..60]);
    let v6 = Ipv6Addr::from(ip_octets);
    let external_ip = match v6.to_ipv4_mapped() {
        Some(v4) => IpAddr::V4(v4),
        None => IpAddr::V6(v6),
    };
    Ok(PcpMapResponse {
        result_code: raw[3],
        lifetime_secs: u32::from_be_bytes([raw[4], raw[5], raw[6], raw[7]]),
        epoch_time: u32::from_be_bytes([raw[8], raw[9], raw[10], raw[11]]),
        nonce,
        protocol: raw[36],
        internal_port: u16::from_be_bytes([raw[40], raw[41]]),
        external_port: u16::from_be_bytes([raw[42], raw[43]]),
        external_ip,
    })
}

/// Encode an RFC 6886 NAT-PMP mapping request packet (`opcode=1` UDP, `opcode=2` TCP).
pub fn encode_natpmp_map_request(
    opcode: u8,
    internal_port: u16,
    external_port: u16,
    lifetime_secs: u32,
) -> [u8; 12] {
    let mut pkt = [0u8; 12];
    pkt[0] = 0; // version 0
    pkt[1] = opcode;
    // bytes 2..4 reserved = 0
    pkt[4..6].copy_from_slice(&internal_port.to_be_bytes());
    pkt[6..8].copy_from_slice(&external_port.to_be_bytes());
    pkt[8..12].copy_from_slice(&lifetime_secs.to_be_bytes());
    pkt
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NatPmpMapResponse {
    pub opcode: u8,
    pub result_code: u16,
    pub internal_port: u16,
    pub external_port: u16,
    pub lifetime_secs: u32,
}

pub fn decode_natpmp_map_response(raw: &[u8]) -> Result<NatPmpMapResponse> {
    if raw.len() < 16 {
        return Err(MonarrError::Parse("truncated NAT-PMP response".into()));
    }
    if raw[0] != 0 {
        return Err(MonarrError::Parse("unsupported NAT-PMP version".into()));
    }
    Ok(NatPmpMapResponse {
        opcode: raw[1],
        result_code: u16::from_be_bytes([raw[2], raw[3]]),
        internal_port: u16::from_be_bytes([raw[8], raw[9]]),
        external_port: u16::from_be_bytes([raw[10], raw[11]]),
        lifetime_secs: u32::from_be_bytes([raw[12], raw[13], raw[14], raw[15]]),
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MappingOutcome {
    pub external_port: u16,
    pub external_ip: Option<IpAddr>,
    pub lifetime_secs: u32,
}

/// Classify whether an SSDP reply belongs to UPnP IGD:2 or IGD:1 (ignoring non-IGD LAN devices like DLNA/Sonos).
pub fn classify_ssdp_igd_version(raw_response: &str) -> Option<u8> {
    let mut found: Option<u8> = None;
    for line in raw_response.lines() {
        let trimmed = line.trim();
        let Some((k, v)) = trimmed.split_once(':') else {
            continue;
        };
        let key = k.trim();
        if key.eq_ignore_ascii_case("st") || key.eq_ignore_ascii_case("usn") {
            let val = v.trim();
            if val.contains("InternetGatewayDevice:2") || val.contains("WANIPConnection:2") {
                return Some(2);
            }
            if val.contains("InternetGatewayDevice:1")
                || val.contains("WANIPConnection:1")
                || val.contains("WANPPPConnection:1")
            {
                found = Some(1);
            }
        }
    }
    found
}

/// Extract a UPnP IGD `LOCATION:` URL from an SSDP `M-SEARCH` reply, allowing only private LAN hosts.
pub fn parse_ssdp_location(raw_response: &str) -> Option<Url> {
    for line in raw_response.lines() {
        let trimmed = line.trim();
        if let Some((k, v)) = trimmed.split_once(':') {
            if k.trim().eq_ignore_ascii_case("location") {
                if let Ok(url) = Url::parse(v.trim()) {
                    if matches!(url.scheme(), "http") && is_private_lan_url(&url) {
                        return Some(url);
                    }
                }
            }
        }
    }
    None
}

fn is_private_lan_url(url: &Url) -> bool {
    match url.host() {
        // Restrict strictly to RFC1918 private LAN addresses (10/8, 172.16/12, 192.168/16).
        // Explicitly excludes link-local 169.254.0.0/16 (cloud IMDS 169.254.169.254), loopback,
        // and public/routable addresses.
        Some(url::Host::Ipv4(v4)) => v4.is_private(),
        _ => false,
    }
}

fn build_portmap_http_client() -> Result<Client> {
    Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(3))
        .build()
        .map_err(|e| MonarrError::Network(format!("failed to build portmap HTTP client: {e}")))
}

async fn read_response_text_capped(resp: reqwest::Response, max_bytes: usize) -> Option<String> {
    if !resp.status().is_success() {
        return None;
    }
    read_any_response_text_capped(resp, max_bytes).await
}

async fn read_any_response_text_capped(
    mut resp: reqwest::Response,
    max_bytes: usize,
) -> Option<String> {
    if resp
        .content_length()
        .is_some_and(|len| len > max_bytes as u64)
    {
        return None;
    }
    let initial_cap = resp
        .content_length()
        .and_then(|l| usize::try_from(l).ok())
        .map(|l| l.min(max_bytes))
        .unwrap_or(0);
    let mut raw = Vec::with_capacity(initial_cap);
    while let Some(chunk) = resp.chunk().await.ok()? {
        if raw.len().saturating_add(chunk.len()) > max_bytes {
            return None;
        }
        raw.extend_from_slice(&chunk);
    }
    String::from_utf8(raw).ok()
}

async fn fetch_upnp_description_xml(http: &Client, location: &Url) -> Option<String> {
    if location.scheme() != "http" || !is_private_lan_url(location) {
        return None;
    }
    let resp = http
        .get(location.clone())
        .timeout(Duration::from_secs(3))
        .send()
        .await
        .ok()?;
    read_response_text_capped(resp, MAX_UPNP_XML_BYTES).await
}

/// Extract the UPnP WANIPConnection / WANPPPConnection `<controlURL>` from an IGD XML description.
pub fn extract_upnp_control_url(base_url: &Url, xml: &str) -> Option<(Url, String)> {
    for service_type in [
        "urn:schemas-upnp-org:service:WANIPConnection:2",
        "urn:schemas-upnp-org:service:WANIPConnection:1",
        "urn:schemas-upnp-org:service:WANPPPConnection:1",
    ] {
        if let Some(pos) = xml.find(service_type) {
            let tail = &xml[pos..];
            let section_end = tail.find("</service>").unwrap_or(tail.len());
            let section = &tail[..section_end];
            if let Some(ctrl_path) = extract_xml_tag_text(section, "controlURL") {
                if let Ok(resolved) = base_url.join(ctrl_path.trim()) {
                    if resolved.scheme() == "http" && is_private_lan_url(&resolved) {
                        return Some((resolved, service_type.to_string()));
                    }
                }
            }
        }
    }
    None
}

fn extract_xml_tag_text<'a>(xml: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let s = xml.find(&open)? + open.len();
    let e = xml[s..].find(&close)? + s;
    Some(&xml[s..e])
}

/// Parse Linux `/proc/net/route` content, filtering default routes (`Destination == 00000000`)
/// with `RTF_UP | RTF_GATEWAY` (`flags & 0x3 == 0x3`) and selecting the lowest `Metric`.
pub fn parse_proc_net_route_gateway(txt: &str) -> Option<Ipv4Addr> {
    let mut best: Option<(u32, Ipv4Addr)> = None;
    for line in txt.lines().skip(1) {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 7 || cols[1] != "00000000" {
            continue;
        }
        let Ok(flags) = u32::from_str_radix(cols[3], 16) else {
            continue;
        };
        if (flags & 0x3) != 0x3 {
            continue;
        }
        let Ok(gw_le) = u32::from_str_radix(cols[2], 16) else {
            continue;
        };
        let ip = Ipv4Addr::from(gw_le.swap_bytes());
        if ip.is_unspecified() {
            continue;
        }
        let metric: u32 = cols[6].parse().unwrap_or(u32::MAX);
        if best.is_none_or(|(best_m, _)| metric < best_m) {
            best = Some((metric, ip));
        }
    }
    best.map(|(_, ip)| ip)
}

/// Parse `/proc/net/route` on Linux for the lowest-metric active default IPv4 gateway address.
fn discover_default_gateway_v4() -> Option<Ipv4Addr> {
    #[cfg(target_os = "linux")]
    {
        if let Ok(txt) = std::fs::read_to_string("/proc/net/route") {
            return parse_proc_net_route_gateway(&txt);
        }
    }
    None
}

async fn discover_local_ip_for_peer(peer: SocketAddr) -> Option<Ipv4Addr> {
    let sock = UdpSocket::bind("0.0.0.0:0").await.ok()?;
    sock.connect(peer).await.ok()?;
    match sock.local_addr().ok()?.ip() {
        IpAddr::V4(v4) if !v4.is_unspecified() => Some(v4),
        _ => None,
    }
}

async fn pcp_map_single_proto(
    sock: &UdpSocket,
    target: SocketAddr,
    client_ip: IpAddr,
    protocol: u8,
    port: u16,
    lifetime: u32,
) -> Option<PcpMapResponse> {
    let mut nonce = [0u8; 12];
    rand::thread_rng().fill_bytes(&mut nonce);
    let req = encode_pcp_map_request(client_ip, nonce, protocol, port, port, lifetime);
    let mut buf = [0u8; 128];

    for wait_ms in [250u64, 500, 1000] {
        if sock.send_to(&req, target).await.is_err() {
            return None;
        }
        let deadline = TokioInstant::now() + Duration::from_millis(wait_ms);
        loop {
            let rem = deadline.saturating_duration_since(TokioInstant::now());
            if rem.is_zero() {
                break;
            }
            match tokio::time::timeout(rem, sock.recv_from(&mut buf)).await {
                Ok(Ok((n, src))) if src.ip() == target.ip() => {
                    if let Ok(resp) = decode_pcp_map_response(&buf[..n]) {
                        if resp.nonce == nonce
                            && resp.protocol == protocol
                            && resp.internal_port == port
                        {
                            return (resp.result_code == 0).then_some(resp);
                        }
                    }
                }
                Ok(Ok(_)) => continue,
                _ => break,
            }
        }
    }
    None
}

async fn try_pcp_map_target(
    target: SocketAddr,
    client_ip: IpAddr,
    port: u16,
    map_udp: bool,
    lifetime: u32,
) -> Option<MappingOutcome> {
    let sock = UdpSocket::bind("0.0.0.0:0").await.ok()?;
    let tcp_resp =
        pcp_map_single_proto(&sock, target, client_ip, PCP_PROTO_TCP, port, lifetime).await?;
    let mut granted_lifetime = tcp_resp.lifetime_secs;
    if map_udp {
        if let Some(udp_resp) =
            pcp_map_single_proto(&sock, target, client_ip, PCP_PROTO_UDP, port, lifetime).await
        {
            if udp_resp.lifetime_secs > 0 && udp_resp.lifetime_secs < granted_lifetime {
                granted_lifetime = udp_resp.lifetime_secs;
            }
        }
    }
    let ext_ip = if tcp_resp.external_ip.is_unspecified() {
        None
    } else {
        Some(tcp_resp.external_ip)
    };
    Some(MappingOutcome {
        external_port: tcp_resp.external_port,
        external_ip: ext_ip,
        lifetime_secs: granted_lifetime,
    })
}

async fn try_pcp_map(
    gateway: Ipv4Addr,
    port: u16,
    map_udp: bool,
    lifetime: u32,
) -> Option<MappingOutcome> {
    let target = SocketAddr::new(IpAddr::V4(gateway), NATPMP_PORT);
    let local_ip = discover_local_ip_for_peer(target).await?;
    try_pcp_map_target(target, IpAddr::V4(local_ip), port, map_udp, lifetime).await
}

async fn natpmp_map_single_proto(
    sock: &UdpSocket,
    target: SocketAddr,
    opcode: u8,
    port: u16,
    lifetime: u32,
) -> Option<NatPmpMapResponse> {
    let pkt = encode_natpmp_map_request(opcode, port, port, lifetime);
    let expected_resp_op = opcode.wrapping_add(128);
    let mut buf = [0u8; 64];

    for wait_ms in [250u64, 500, 1000] {
        if sock.send_to(&pkt, target).await.is_err() {
            return None;
        }
        let deadline = TokioInstant::now() + Duration::from_millis(wait_ms);
        loop {
            let rem = deadline.saturating_duration_since(TokioInstant::now());
            if rem.is_zero() {
                break;
            }
            match tokio::time::timeout(rem, sock.recv_from(&mut buf)).await {
                Ok(Ok((n, src))) if src.ip() == target.ip() => {
                    if let Ok(resp) = decode_natpmp_map_response(&buf[..n]) {
                        if resp.opcode == expected_resp_op && resp.internal_port == port {
                            return (resp.result_code == 0).then_some(resp);
                        }
                    }
                }
                Ok(Ok(_)) => continue,
                _ => break,
            }
        }
    }
    None
}

async fn natpmp_query_external_ip(sock: &UdpSocket, target: SocketAddr) -> Option<Ipv4Addr> {
    let req = [0u8, 0u8]; // version 0, opcode 0 (external address)
    if sock.send_to(&req, target).await.is_err() {
        return None;
    }
    let mut buf = [0u8; 32];
    if let Ok(Ok((n, src))) =
        tokio::time::timeout(Duration::from_millis(400), sock.recv_from(&mut buf)).await
    {
        if src.ip() == target.ip() && n >= 12 && buf[0] == 0 && buf[1] == 128 {
            let result_code = u16::from_be_bytes([buf[2], buf[3]]);
            if result_code == 0 {
                let ip = Ipv4Addr::new(buf[8], buf[9], buf[10], buf[11]);
                if !ip.is_unspecified() {
                    return Some(ip);
                }
            }
        }
    }
    None
}

async fn try_natpmp_map_target(
    target: SocketAddr,
    port: u16,
    map_udp: bool,
    lifetime: u32,
) -> Option<MappingOutcome> {
    let sock = UdpSocket::bind("0.0.0.0:0").await.ok()?;
    let tcp_resp = natpmp_map_single_proto(&sock, target, 2, port, lifetime).await?;
    let mut granted_lifetime = tcp_resp.lifetime_secs;
    if map_udp {
        // Checked UDP mapping response (not fire-and-forget).
        let udp_resp = natpmp_map_single_proto(&sock, target, 1, port, lifetime).await;
        if let Some(ur) = udp_resp {
            if ur.lifetime_secs > 0 && ur.lifetime_secs < granted_lifetime {
                granted_lifetime = ur.lifetime_secs;
            }
        }
    }
    let external_ip = if lifetime > 0 {
        natpmp_query_external_ip(&sock, target)
            .await
            .map(IpAddr::V4)
    } else {
        None
    };
    Some(MappingOutcome {
        external_port: tcp_resp.external_port,
        external_ip,
        lifetime_secs: granted_lifetime,
    })
}

async fn try_natpmp_map(
    gateway: Ipv4Addr,
    port: u16,
    map_udp: bool,
    lifetime: u32,
) -> Option<MappingOutcome> {
    let target = SocketAddr::new(IpAddr::V4(gateway), NATPMP_PORT);
    try_natpmp_map_target(target, port, map_udp, lifetime).await
}

/// Loop SSDP `recv_from` until `mx_deadline`, skipping non-IGD LAN devices (e.g. DLNA/Sonos)
/// and preferring `IGD:2` over `IGD:1`.
async fn discover_ssdp_igd_location_on_socket(
    sock: &UdpSocket,
    target: SocketAddr,
    mx_deadline: Duration,
) -> Option<(Url, u8)> {
    for st in [
        "urn:schemas-upnp-org:device:InternetGatewayDevice:2",
        "urn:schemas-upnp-org:device:InternetGatewayDevice:1",
    ] {
        let msearch = format!(
            "M-SEARCH * HTTP/1.1\r\nHOST: {UPNP_MULTICAST_ADDR}\r\nMAN: \"ssdp:discover\"\r\nMX: 2\r\nST: {st}\r\n\r\n"
        );
        let _ = sock.send_to(msearch.as_bytes(), target).await;
    }

    let deadline = TokioInstant::now() + mx_deadline;
    let mut best_igd1: Option<Url> = None;
    let mut buf = [0u8; 2048];

    loop {
        let rem = deadline.saturating_duration_since(TokioInstant::now());
        if rem.is_zero() {
            break;
        }
        let Ok(Ok((n, _))) = tokio::time::timeout(rem, sock.recv_from(&mut buf)).await else {
            break;
        };
        let text = String::from_utf8_lossy(&buf[..n]);
        let Some(ver) = classify_ssdp_igd_version(&text) else {
            // Skip non-IGD LAN replies (DLNA, Sonos, MediaRenderer, etc.).
            continue;
        };
        let Some(location) = parse_ssdp_location(&text) else {
            continue;
        };
        if ver == 2 {
            return Some((location, 2));
        }
        if best_igd1.is_none() {
            best_igd1 = Some(location);
        }
    }

    best_igd1.map(|u| (u, 1))
}

async fn discover_upnp_control(http: &Client) -> Option<(Url, String)> {
    let sock = UdpSocket::bind("0.0.0.0:0").await.ok()?;
    let mcast: SocketAddr = UPNP_MULTICAST_ADDR.parse().ok()?;
    let (location, _) =
        discover_ssdp_igd_location_on_socket(&sock, mcast, Duration::from_secs(3)).await?;
    let xml = fetch_upnp_description_xml(http, &location).await?;
    extract_upnp_control_url(&location, &xml)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SoapOutcome {
    Success,
    OnlyPermanentLeasesSupported,
    Failed,
}

async fn send_upnp_soap_action(
    http: &Client,
    control_url: &Url,
    service_type: &str,
    action: &str,
    body_inner: &str,
) -> SoapOutcome {
    let envelope = format!(
        "<?xml version=\"1.0\"?><s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\"><s:Body>{body_inner}</s:Body></s:Envelope>"
    );
    let Ok(resp) = http
        .post(control_url.clone())
        .timeout(Duration::from_secs(3))
        .header("Content-Type", "text/xml; charset=\"utf-8\"")
        .header("SOAPAction", format!("\"{service_type}#{action}\""))
        .body(envelope)
        .send()
        .await
    else {
        return SoapOutcome::Failed;
    };
    if resp.status().is_success() {
        return SoapOutcome::Success;
    }
    if let Some(body) = read_any_response_text_capped(resp, MAX_UPNP_SOAP_RESP_BYTES).await {
        if body.contains("<errorCode>725</errorCode>")
            || body.contains("OnlyPermanentLeasesSupported")
        {
            return SoapOutcome::OnlyPermanentLeasesSupported;
        }
    }
    SoapOutcome::Failed
}

async fn upnp_add_mapping(
    http: &Client,
    control_url: &Url,
    service_type: &str,
    port: u16,
    map_udp: bool,
    local_ip: Ipv4Addr,
) -> Option<MappingOutcome> {
    let mut tcp_ok = false;
    let mut effective_lease = LEASE_SECS;
    let protos: &[&str] = if map_udp { &["TCP", "UDP"] } else { &["TCP"] };
    for proto in protos {
        let make_inner = |lease: u32| {
            format!(
                "<u:AddPortMapping xmlns:u=\"{service_type}\"><NewRemoteHost></NewRemoteHost><NewExternalPort>{port}</NewExternalPort><NewProtocol>{proto}</NewProtocol><NewInternalPort>{port}</NewInternalPort><NewInternalClient>{local_ip}</NewInternalClient><NewEnabled>1</NewEnabled><NewPortMappingDescription>monarr-bt</NewPortMappingDescription><NewLeaseDuration>{lease}</NewLeaseDuration></u:AddPortMapping>"
            )
        };
        let mut res = send_upnp_soap_action(
            http,
            control_url,
            service_type,
            "AddPortMapping",
            &make_inner(LEASE_SECS),
        )
        .await;
        if res == SoapOutcome::OnlyPermanentLeasesSupported {
            // UPnP 725 fallback: retry with NewLeaseDuration = 0 (permanent lease).
            res = send_upnp_soap_action(
                http,
                control_url,
                service_type,
                "AddPortMapping",
                &make_inner(0),
            )
            .await;
            if res == SoapOutcome::Success {
                effective_lease = 0;
            }
        }
        if res == SoapOutcome::Success && *proto == "TCP" {
            tcp_ok = true;
        }
    }
    tcp_ok.then_some(MappingOutcome {
        external_port: port,
        external_ip: None,
        lifetime_secs: if effective_lease == 0 {
            LEASE_SECS
        } else {
            effective_lease
        },
    })
}

async fn upnp_delete_mapping(
    http: &Client,
    control_url: &Url,
    service_type: &str,
    port: u16,
    map_udp: bool,
) {
    let protos: &[&str] = if map_udp { &["TCP", "UDP"] } else { &["TCP"] };
    for proto in protos {
        let inner = format!(
            "<u:DeletePortMapping xmlns:u=\"{service_type}\"><NewRemoteHost></NewRemoteHost><NewExternalPort>{port}</NewExternalPort><NewProtocol>{proto}</NewProtocol></u:DeletePortMapping>"
        );
        let _ = send_upnp_soap_action(http, control_url, service_type, "DeletePortMapping", &inner)
            .await;
    }
}

/// Spawn opt-in PCP -> NAT-PMP -> UPnP IGD port mapping loop, returning a `PortMapHandle`
/// with shared `PortMapStatus` snapshot and clean shutdown flush.
/// Refuses to run when VPN/proxy kill-switch is active.
pub fn spawn_port_mapping_loop_with_handle(
    cancel: CancellationToken,
    listen_port: u16,
    enable_utp: bool,
    bind_interface: Option<&str>,
    proxy_url: Option<&str>,
) -> PortMapHandle {
    let status = Arc::new(RwLock::new(PortMapStatus::default()));
    if listen_port == 0
        || crate::net_guard::non_empty_opt(bind_interface).is_some()
        || crate::net_guard::non_empty_opt(proxy_url).is_some()
    {
        debug!("skipping PCP/NAT-PMP/UPnP port mapping (VPN/proxy active or ephemeral port)");
        return PortMapHandle { status, join: None };
    }

    let status_bg = Arc::clone(&status);
    let join = tokio::spawn(async move {
        let Ok(http) = build_portmap_http_client() else {
            debug!("skipping port mapping: failed to construct hardened HTTP client");
            return;
        };

        let mut gateway = discover_default_gateway_v4();
        let mut upnp = discover_upnp_control(&http).await;
        let mut active_proto = PortMapProtocol::None;

        loop {
            // Re-discover gateway/UPnP whenever currently unmapped or after a renewal failure.
            if active_proto == PortMapProtocol::None {
                if gateway.is_none() {
                    gateway = discover_default_gateway_v4();
                }
                if upnp.is_none() {
                    upnp = discover_upnp_control(&http).await;
                }
            }

            // Preference order: PCP (RFC 6887) -> NAT-PMP (RFC 6886) -> UPnP IGD:2/1.
            // Stop on the first protocol that succeeds (avoids dual-protocol 718 conflicts).
            let mut outcome: Option<(PortMapProtocol, MappingOutcome)> = None;

            if let Some(gw) = gateway {
                if let Some(res) = try_pcp_map(gw, listen_port, enable_utp, LEASE_SECS).await {
                    debug!(%gw, ext_port = res.external_port, lease = res.lifetime_secs, "PCP port mapping active");
                    outcome = Some((PortMapProtocol::Pcp, res));
                } else if let Some(res) =
                    try_natpmp_map(gw, listen_port, enable_utp, LEASE_SECS).await
                {
                    debug!(%gw, ext_port = res.external_port, lease = res.lifetime_secs, "NAT-PMP port mapping active");
                    outcome = Some((PortMapProtocol::NatPmp, res));
                }
            }

            if outcome.is_none() {
                if let Some((ref ctrl_url, ref stype)) = upnp {
                    let peer = SocketAddr::new(
                        ctrl_url
                            .host_str()
                            .and_then(|h| h.parse().ok())
                            .unwrap_or(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1))),
                        ctrl_url.port_or_known_default().unwrap_or(80),
                    );
                    if let Some(local_ip) = discover_local_ip_for_peer(peer).await {
                        if let Some(res) = upnp_add_mapping(
                            &http,
                            ctrl_url,
                            stype,
                            listen_port,
                            enable_utp,
                            local_ip,
                        )
                        .await
                        {
                            info!(port = listen_port, "UPnP IGD port mapping active");
                            outcome = Some((PortMapProtocol::Upnp, res));
                        }
                    }
                }
            }

            let sleep_dur = match outcome {
                Some((proto, res)) => {
                    active_proto = proto;
                    if let Ok(mut st) = status_bg.write() {
                        st.protocol = proto;
                        st.active = true;
                        st.external_port = Some(res.external_port);
                        st.external_ip = res.external_ip;
                        st.lease_secs = Some(res.lifetime_secs);
                        st.last_error = None;
                    }
                    compute_renewal_interval(res.lifetime_secs)
                }
                None => {
                    // Force fresh discovery on next cycle after renewal/mapping failure.
                    active_proto = PortMapProtocol::None;
                    gateway = None;
                    upnp = None;
                    if let Ok(mut st) = status_bg.write() {
                        st.protocol = PortMapProtocol::None;
                        st.active = false;
                        st.last_error = Some("port mapping discovery/renewal failed".into());
                    }
                    Duration::from_secs(REDISCOVERY_RETRY_SECS)
                }
            };

            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = tokio::time::sleep(sleep_dur) => {}
            }
        }

        // Clean shutdown flush: delete only the active protocol mapping.
        match active_proto {
            PortMapProtocol::Pcp => {
                if let Some(gw) = gateway {
                    let _ = try_pcp_map(gw, listen_port, enable_utp, 0).await;
                }
            }
            PortMapProtocol::NatPmp => {
                if let Some(gw) = gateway {
                    let _ = try_natpmp_map(gw, listen_port, enable_utp, 0).await;
                }
            }
            PortMapProtocol::Upnp => {
                if let Some((ref ctrl_url, ref stype)) = upnp {
                    upnp_delete_mapping(&http, ctrl_url, stype, listen_port, enable_utp).await;
                }
            }
            PortMapProtocol::None => {}
        }
        if let Ok(mut st) = status_bg.write() {
            st.active = false;
        }
    });

    PortMapHandle {
        status,
        join: Some(join),
    }
}

/// Spawn opt-in PCP -> NAT-PMP -> UPnP IGD port mapping loop. Refuses to run when VPN/proxy kill-switch is active.
pub fn spawn_port_mapping_loop(
    cancel: CancellationToken,
    listen_port: u16,
    enable_utp: bool,
    bind_interface: Option<&str>,
    proxy_url: Option<&str>,
) {
    let _ = spawn_port_mapping_loop_with_handle(
        cancel,
        listen_port,
        enable_utp,
        bind_interface,
        proxy_url,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn natpmp_packet_encode_and_decode_and_renewal_interval() {
        let req = encode_natpmp_map_request(2, 6881, 6881, 3600);
        assert_eq!(req[0], 0);
        assert_eq!(req[1], 2);
        assert_eq!(u16::from_be_bytes([req[4], req[5]]), 6881);
        assert_eq!(u32::from_be_bytes([req[8], req[9], req[10], req[11]]), 3600);

        let mut resp = [0u8; 16];
        resp[1] = 130;
        resp[8..10].copy_from_slice(&6881u16.to_be_bytes());
        resp[10..12].copy_from_slice(&6881u16.to_be_bytes());
        resp[12..16].copy_from_slice(&300u32.to_be_bytes());
        let parsed = decode_natpmp_map_response(&resp).unwrap();
        assert_eq!(parsed.opcode, 130);
        assert_eq!(parsed.result_code, 0);
        assert_eq!(parsed.external_port, 6881);
        assert_eq!(parsed.lifetime_secs, 300);
        assert_eq!(
            compute_renewal_interval(parsed.lifetime_secs),
            Duration::from_secs(150)
        );
        assert_eq!(
            compute_renewal_interval(7200),
            Duration::from_secs(RENEW_INTERVAL_SECS)
        );
    }

    #[test]
    fn pcp_map_packet_encode_and_decode_roundtrip() {
        let nonce = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12];
        let req = encode_pcp_map_request(
            IpAddr::V4(Ipv4Addr::new(192, 168, 1, 50)),
            nonce,
            PCP_PROTO_TCP,
            6881,
            6881,
            3600,
        );
        assert_eq!(req[0], 2);
        assert_eq!(req[1], 1);
        assert_eq!(req[36], 6);
        assert_eq!(u16::from_be_bytes([req[40], req[41]]), 6881);

        let mut resp = [0u8; 60];
        resp[0] = 2;
        resp[1] = 0x81;
        resp[3] = 0; // SUCCESS
        resp[4..8].copy_from_slice(&600u32.to_be_bytes());
        resp[8..12].copy_from_slice(&42u32.to_be_bytes());
        resp[24..36].copy_from_slice(&nonce);
        resp[36] = PCP_PROTO_TCP;
        resp[40..42].copy_from_slice(&6881u16.to_be_bytes());
        resp[42..44].copy_from_slice(&51413u16.to_be_bytes());
        resp[44..60].copy_from_slice(&Ipv4Addr::new(203, 0, 113, 9).to_ipv6_mapped().octets());
        let parsed = decode_pcp_map_response(&resp).unwrap();
        assert_eq!(parsed.result_code, 0);
        assert_eq!(parsed.lifetime_secs, 600);
        assert_eq!(parsed.external_port, 51413);
        assert_eq!(
            parsed.external_ip,
            IpAddr::V4(Ipv4Addr::new(203, 0, 113, 9))
        );
    }

    #[test]
    fn proc_net_route_selects_lowest_metric_up_gateway() {
        // Columns: Iface Destination Gateway Flags RefCnt Use Metric Mask MTU Window IRTT
        // 0101A8C0 (LE) -> 192.168.1.1, 010011AC (LE) -> 172.17.0.1, 0100000A (LE) -> 10.0.0.1
        let sample = "\
Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\tMTU\tWindow\tIRTT
docker0\t00000000\t010011AC\t0003\t0\t0\t600\t00000000\t0\t0\t0
eth1\t00000000\t0100000A\t0001\t0\t0\t10\t00000000\t0\t0\t0
eth0\t00000000\t0101A8C0\t0003\t0\t0\t100\t00000000\t0\t0\t0
eth0\t0001A8C0\t00000000\t0001\t0\t0\t100\t00FFFFFF\t0\t0\t0
";
        // eth1 has metric 10 but flags=0x0001 (missing RTF_GATEWAY 0x2) -> ignored.
        // docker0 has metric 600; eth0 has metric 100 -> must pick eth0 (192.168.1.1).
        assert_eq!(
            parse_proc_net_route_gateway(sample),
            Some(Ipv4Addr::new(192, 168, 1, 1))
        );
    }

    #[tokio::test]
    async fn ssdp_discovery_skips_non_igd_devices_and_selects_igd2() {
        let responder = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let responder_addr = responder.local_addr().unwrap();

        let srv = tokio::spawn(async move {
            let mut buf = [0u8; 1024];
            let (_, client_addr) = responder.recv_from(&mut buf).await.unwrap();
            // First reply: fast LAN MediaRenderer (non-IGD) -> must be skipped!
            let non_igd = "HTTP/1.1 200 OK\r\nST: urn:schemas-upnp-org:device:MediaRenderer:1\r\nLOCATION: http://192.168.1.99:1400/xml/device_description.xml\r\n\r\n";
            responder
                .send_to(non_igd.as_bytes(), client_addr)
                .await
                .unwrap();
            // Second reply: IGD:2 router -> must be selected!
            let igd2 = "HTTP/1.1 200 OK\r\nST: urn:schemas-upnp-org:device:InternetGatewayDevice:2\r\nLOCATION: http://192.168.1.1:5000/rootDesc.xml\r\n\r\n";
            responder
                .send_to(igd2.as_bytes(), client_addr)
                .await
                .unwrap();
        });

        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let (loc, ver) = discover_ssdp_igd_location_on_socket(
            &client,
            responder_addr,
            Duration::from_millis(500),
        )
        .await
        .expect("must skip MediaRenderer and discover IGD:2");
        assert_eq!(ver, 2);
        assert_eq!(loc.as_str(), "http://192.168.1.1:5000/rootDesc.xml");
        srv.await.unwrap();
    }

    #[tokio::test]
    async fn natpmp_mock_honors_granted_lifetime_300_to_150s_and_checks_udp() {
        let srv_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let srv_addr = srv_sock.local_addr().unwrap();

        let srv = tokio::spawn(async move {
            let mut buf = [0u8; 64];
            // Expect TCP map (op=2), UDP map (op=1), and external IP query (op=0).
            for _ in 0..3 {
                let (n, cli) = srv_sock.recv_from(&mut buf).await.unwrap();
                if n >= 12 && buf[0] == 0 && matches!(buf[1], 1 | 2) {
                    let op = buf[1];
                    let int_port = u16::from_be_bytes([buf[4], buf[5]]);
                    let mut resp = [0u8; 16];
                    resp[0] = 0;
                    resp[1] = op + 128;
                    resp[8..10].copy_from_slice(&int_port.to_be_bytes());
                    resp[10..12].copy_from_slice(&int_port.to_be_bytes());
                    resp[12..16].copy_from_slice(&300u32.to_be_bytes());
                    srv_sock.send_to(&resp, cli).await.unwrap();
                } else if n >= 2 && buf[0] == 0 && buf[1] == 0 {
                    let mut resp = [0u8; 12];
                    resp[1] = 128;
                    resp[8..12].copy_from_slice(&[198, 51, 100, 7]);
                    srv_sock.send_to(&resp, cli).await.unwrap();
                }
            }
        });

        let outcome = try_natpmp_map_target(srv_addr, 6881, true, LEASE_SECS)
            .await
            .expect("NAT-PMP mapping must succeed");
        assert_eq!(outcome.external_port, 6881);
        assert_eq!(outcome.lifetime_secs, 300);
        assert_eq!(
            compute_renewal_interval(outcome.lifetime_secs),
            Duration::from_secs(150)
        );
        assert_eq!(
            outcome.external_ip,
            Some(IpAddr::V4(Ipv4Addr::new(198, 51, 100, 7)))
        );
        srv.await.unwrap();
    }

    #[tokio::test]
    async fn upnp_725_only_permanent_leases_supported_falls_back_to_zero_lease() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let saw_zero_lease = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let saw_zero_c = Arc::clone(&saw_zero_lease);

        let srv = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut s, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 4096];
                let n = s.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]);
                if req.contains("<NewLeaseDuration>0</NewLeaseDuration>") {
                    saw_zero_c.store(true, std::sync::atomic::Ordering::SeqCst);
                    let resp =
                        "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok";
                    s.write_all(resp.as_bytes()).await.unwrap();
                } else {
                    let body = "<errorCode>725</errorCode><errorDescription>OnlyPermanentLeasesSupported</errorDescription>";
                    let resp = format!(
                        "HTTP/1.1 500 Internal Server Error\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    s.write_all(resp.as_bytes()).await.unwrap();
                }
            }
        });

        let http = build_portmap_http_client().unwrap();
        let ctrl = Url::parse(&format!("http://{addr}/ctl/IPConn")).unwrap();
        let res = upnp_add_mapping(
            &http,
            &ctrl,
            "urn:schemas-upnp-org:service:WANIPConnection:2",
            6881,
            false,
            Ipv4Addr::new(192, 168, 1, 10),
        )
        .await;
        assert!(res.is_some(), "UPnP 725 fallback must succeed");
        assert!(saw_zero_lease.load(std::sync::atomic::Ordering::SeqCst));
        srv.await.unwrap();
    }

    #[test]
    fn upnp_ssdp_and_control_url_parsing_rejects_non_lan() {
        let ssdp = "HTTP/1.1 200 OK\r\nLOCATION: http://192.168.1.1:5000/rootDesc.xml\r\n\r\n";
        let loc = parse_ssdp_location(ssdp).unwrap();
        assert_eq!(loc.as_str(), "http://192.168.1.1:5000/rootDesc.xml");

        let external_ssdp = "HTTP/1.1 200 OK\r\nLOCATION: http://8.8.8.8:5000/rootDesc.xml\r\n\r\n";
        assert!(parse_ssdp_location(external_ssdp).is_none());

        let xml = r#"
            <root><device><serviceList><service>
                <serviceType>urn:schemas-upnp-org:service:WANIPConnection:1</serviceType>
                <controlURL>/ctl/IPConn</controlURL>
            </service></serviceList></device></root>
        "#;
        let (ctrl, stype) = extract_upnp_control_url(&loc, xml).unwrap();
        assert_eq!(ctrl.as_str(), "http://192.168.1.1:5000/ctl/IPConn");
        assert_eq!(stype, "urn:schemas-upnp-org:service:WANIPConnection:1");
    }

    #[tokio::test]
    async fn upnp_rejects_imds_link_local_redirects_non_http_and_oversized_xml() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // Cloud IMDS (169.254.169.254) and loopback must be rejected.
        let imds_ssdp =
            "HTTP/1.1 200 OK\r\nLOCATION: http://169.254.169.254/latest/meta-data/\r\n\r\n";
        assert!(parse_ssdp_location(imds_ssdp).is_none());
        let loop_ssdp = "HTTP/1.1 200 OK\r\nLOCATION: http://127.0.0.1:8787/rootDesc.xml\r\n\r\n";
        assert!(parse_ssdp_location(loop_ssdp).is_none());

        // controlURL pointing to IMDS or non-http scheme must be rejected.
        let base = Url::parse("http://192.168.1.1:5000/rootDesc.xml").unwrap();
        let imds_xml = "<service><serviceType>urn:schemas-upnp-org:service:WANIPConnection:1</serviceType><controlURL>http://169.254.169.254/latest/meta-data/</controlURL></service>";
        assert!(extract_upnp_control_url(&base, imds_xml).is_none());
        let https_xml = "<service><serviceType>urn:schemas-upnp-org:service:WANIPConnection:1</serviceType><controlURL>https://192.168.1.1:5000/ctl</controlURL></service>";
        assert!(extract_upnp_control_url(&base, https_xml).is_none());

        // Hardened portmap HTTP client must refuse 302 redirects and >64 KiB XML bodies.
        let http = build_portmap_http_client().unwrap();

        let redir_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let redir_addr = redir_listener.local_addr().unwrap();
        let target_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target_addr = target_listener.local_addr().unwrap();
        let target_hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let target_hits_c = std::sync::Arc::clone(&target_hits);
        tokio::spawn(async move {
            if let Ok((mut s, _)) = target_listener.accept().await {
                target_hits_c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let _ = s
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                    .await;
            }
        });
        tokio::spawn(async move {
            if let Ok((mut s, _)) = redir_listener.accept().await {
                let mut buf = [0u8; 512];
                let _ = s.read(&mut buf).await;
                let resp = format!(
                    "HTTP/1.1 302 Found\r\nLocation: http://{target_addr}/secret\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = s.write_all(resp.as_bytes()).await;
            }
        });
        let resp = http
            .get(format!("http://{redir_addr}/rootDesc.xml"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::FOUND);
        assert!(read_response_text_capped(resp, MAX_UPNP_XML_BYTES)
            .await
            .is_none());
        assert_eq!(target_hits.load(std::sync::atomic::Ordering::SeqCst), 0);

        let big_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let big_addr = big_listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut s, _)) = big_listener.accept().await {
                let mut buf = [0u8; 512];
                let _ = s.read(&mut buf).await;
                let body = vec![b'A'; MAX_UPNP_XML_BYTES + 4096];
                let hdr = "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n";
                let _ = s.write_all(hdr.as_bytes()).await;
                let _ = s.write_all(&body).await;
            }
        });
        let big_resp = http
            .get(format!("http://{big_addr}/big.xml"))
            .send()
            .await
            .unwrap();
        assert!(
            read_response_text_capped(big_resp, MAX_UPNP_XML_BYTES)
                .await
                .is_none(),
            "oversized UPnP XML response must be rejected"
        );
    }

    #[tokio::test]
    async fn pcp_mock_maps_tcp_and_udp_and_handle_exposes_status_snapshot() {
        let srv_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let srv_addr = srv_sock.local_addr().unwrap();

        let srv = tokio::spawn(async move {
            let mut buf = [0u8; 128];
            for _ in 0..2 {
                let (n, cli) = srv_sock.recv_from(&mut buf).await.unwrap();
                assert_eq!(n, 60);
                assert_eq!(buf[0], PCP_VERSION);
                assert_eq!(buf[1], PCP_OPCODE_MAP);
                let mut resp = [0u8; 60];
                resp[0] = PCP_VERSION;
                resp[1] = 0x80 | PCP_OPCODE_MAP;
                resp[3] = 0; // SUCCESS
                resp[4..8].copy_from_slice(&400u32.to_be_bytes());
                resp[24..36].copy_from_slice(&buf[24..36]); // echo nonce
                resp[36] = buf[36]; // echo proto
                resp[40..42].copy_from_slice(&buf[40..42]); // internal port
                resp[42..44].copy_from_slice(&51413u16.to_be_bytes()); // assigned ext port
                resp[44..60]
                    .copy_from_slice(&Ipv4Addr::new(203, 0, 113, 42).to_ipv6_mapped().octets());
                srv_sock.send_to(&resp, cli).await.unwrap();
            }
        });

        let res = try_pcp_map_target(
            srv_addr,
            IpAddr::V4(Ipv4Addr::new(192, 168, 1, 20)),
            6881,
            true,
            LEASE_SECS,
        )
        .await
        .expect("PCP mapping must succeed");
        assert_eq!(res.external_port, 51413);
        assert_eq!(res.lifetime_secs, 400);
        assert_eq!(
            res.external_ip,
            Some(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 42)))
        );
        srv.await.unwrap();

        // Kill-switch active (bind_interface set) -> no background task, clean shutdown, inactive status.
        let cancel = CancellationToken::new();
        let handle =
            spawn_port_mapping_loop_with_handle(cancel.clone(), 6881, true, Some("wg0"), None);
        let st = handle.status();
        assert!(!st.active);
        assert_eq!(st.protocol, PortMapProtocol::None);
        handle.shutdown().await;
    }
}
