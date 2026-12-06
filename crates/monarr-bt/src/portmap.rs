use monarr_core::{MonarrError, Result};
use reqwest::Client;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;
use tokio::net::UdpSocket;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info};
use url::Url;

const NATPMP_PORT: u16 = 5351;
const UPNP_MULTICAST_ADDR: &str = "239.255.255.250:1900";
const LEASE_SECS: u32 = 3600;
const RENEW_INTERVAL_SECS: u64 = 1800;
const MAX_UPNP_XML_BYTES: usize = 64 * 1024;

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

async fn read_response_text_capped(
    mut resp: reqwest::Response,
    max_bytes: usize,
) -> Option<String> {
    if !resp.status().is_success() {
        return None;
    }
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

/// Parse `/proc/net/route` on Linux for the default IPv4 gateway address.
fn discover_default_gateway_v4() -> Option<Ipv4Addr> {
    #[cfg(target_os = "linux")]
    {
        if let Ok(txt) = std::fs::read_to_string("/proc/net/route") {
            for line in txt.lines().skip(1) {
                let cols: Vec<&str> = line.split_whitespace().collect();
                if cols.len() >= 3 && cols[1] == "00000000" {
                    if let Ok(gw_le) = u32::from_str_radix(cols[2], 16) {
                        let ip = Ipv4Addr::from(gw_le.swap_bytes());
                        if !ip.is_unspecified() {
                            return Some(ip);
                        }
                    }
                }
            }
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

async fn try_natpmp_map(gateway: Ipv4Addr, port: u16, map_udp: bool, lifetime: u32) -> bool {
    let Ok(sock) = UdpSocket::bind("0.0.0.0:0").await else {
        return false;
    };
    let target = SocketAddr::new(IpAddr::V4(gateway), NATPMP_PORT);
    let mut mapped_tcp = false;
    let pkt_tcp = encode_natpmp_map_request(2, port, port, lifetime);
    if sock.send_to(&pkt_tcp, target).await.is_ok() {
        let mut buf = [0u8; 64];
        if let Ok(Ok((n, _))) =
            tokio::time::timeout(Duration::from_secs(1), sock.recv_from(&mut buf)).await
        {
            if decode_natpmp_map_response(&buf[..n]).is_ok_and(|r| r.result_code == 0) {
                mapped_tcp = true;
            }
        }
    }
    if map_udp {
        let pkt_udp = encode_natpmp_map_request(1, port, port, lifetime);
        let _ = sock.send_to(&pkt_udp, target).await;
    }
    mapped_tcp
}

async fn discover_upnp_control(http: &Client) -> Option<(Url, String)> {
    let sock = UdpSocket::bind("0.0.0.0:0").await.ok()?;
    let msearch = format!(
        "M-SEARCH * HTTP/1.1\r\nHOST: {UPNP_MULTICAST_ADDR}\r\nMAN: \"ssdp:discover\"\r\nMX: 2\r\nST: urn:schemas-upnp-org:device:InternetGatewayDevice:1\r\n\r\n"
    );
    let mcast: SocketAddr = UPNP_MULTICAST_ADDR.parse().ok()?;
    sock.send_to(msearch.as_bytes(), mcast).await.ok()?;
    let mut buf = [0u8; 2048];
    let (n, _) = tokio::time::timeout(Duration::from_secs(3), sock.recv_from(&mut buf))
        .await
        .ok()?
        .ok()?;
    let text = String::from_utf8_lossy(&buf[..n]);
    let location = parse_ssdp_location(&text)?;
    let xml = fetch_upnp_description_xml(http, &location).await?;
    extract_upnp_control_url(&location, &xml)
}

async fn send_upnp_soap_action(
    http: &Client,
    control_url: &Url,
    service_type: &str,
    action: &str,
    body_inner: &str,
) -> bool {
    let envelope = format!(
        "<?xml version=\"1.0\"?><s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\"><s:Body>{body_inner}</s:Body></s:Envelope>"
    );
    let res = http
        .post(control_url.clone())
        .timeout(Duration::from_secs(3))
        .header("Content-Type", "text/xml; charset=\"utf-8\"")
        .header("SOAPAction", format!("\"{service_type}#{action}\""))
        .body(envelope)
        .send()
        .await;
    res.is_ok_and(|r| r.status().is_success())
}

async fn upnp_add_mapping(
    http: &Client,
    control_url: &Url,
    service_type: &str,
    port: u16,
    map_udp: bool,
    local_ip: Ipv4Addr,
) -> bool {
    let mut tcp_ok = false;
    let protos: &[&str] = if map_udp { &["TCP", "UDP"] } else { &["TCP"] };
    for proto in protos {
        let inner = format!(
            "<u:AddPortMapping xmlns:u=\"{service_type}\"><NewRemoteHost></NewRemoteHost><NewExternalPort>{port}</NewExternalPort><NewProtocol>{proto}</NewProtocol><NewInternalPort>{port}</NewInternalPort><NewInternalClient>{local_ip}</NewInternalClient><NewEnabled>1</NewEnabled><NewPortMappingDescription>monarr-bt</NewPortMappingDescription><NewLeaseDuration>{LEASE_SECS}</NewLeaseDuration></u:AddPortMapping>"
        );
        if send_upnp_soap_action(http, control_url, service_type, "AddPortMapping", &inner).await
            && *proto == "TCP"
        {
            tcp_ok = true;
        }
    }
    tcp_ok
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

/// Spawn opt-in NAT-PMP + UPnP IGD port mapping loop. Refuses to run when VPN/proxy kill-switch is active.
pub fn spawn_port_mapping_loop(
    cancel: CancellationToken,
    listen_port: u16,
    enable_utp: bool,
    bind_interface: Option<&str>,
    proxy_url: Option<&str>,
) {
    if listen_port == 0
        || crate::net_guard::non_empty_opt(bind_interface).is_some()
        || crate::net_guard::non_empty_opt(proxy_url).is_some()
    {
        debug!("skipping UPnP/NAT-PMP port mapping (VPN/proxy active or ephemeral port)");
        return;
    }

    tokio::spawn(async move {
        let Ok(http) = build_portmap_http_client() else {
            debug!("skipping UPnP/NAT-PMP port mapping: failed to construct hardened HTTP client");
            return;
        };
        let gateway = discover_default_gateway_v4();
        let upnp = discover_upnp_control(&http).await;

        let renew = || async {
            if let Some(gw) = gateway {
                if try_natpmp_map(gw, listen_port, enable_utp, LEASE_SECS).await {
                    debug!(%gw, port = listen_port, "NAT-PMP port mapping active");
                }
            }
            if let Some((ref ctrl_url, ref stype)) = upnp {
                let peer = SocketAddr::new(
                    ctrl_url
                        .host_str()
                        .and_then(|h| h.parse().ok())
                        .unwrap_or(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1))),
                    ctrl_url.port_or_known_default().unwrap_or(80),
                );
                if let Some(local_ip) = discover_local_ip_for_peer(peer).await {
                    if upnp_add_mapping(&http, ctrl_url, stype, listen_port, enable_utp, local_ip)
                        .await
                    {
                        info!(port = listen_port, "UPnP IGD port mapping active");
                    }
                }
            }
        };

        renew().await;
        let mut tick = tokio::time::interval(Duration::from_secs(RENEW_INTERVAL_SECS));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        tick.tick().await;
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = tick.tick() => renew().await,
            }
        }

        if let Some(gw) = gateway {
            let _ = try_natpmp_map(gw, listen_port, enable_utp, 0).await;
        }
        if let Some((ref ctrl_url, ref stype)) = upnp {
            upnp_delete_mapping(&http, ctrl_url, stype, listen_port, enable_utp).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn natpmp_packet_encode_and_decode() {
        let req = encode_natpmp_map_request(2, 6881, 6881, 3600);
        assert_eq!(req[0], 0);
        assert_eq!(req[1], 2);
        assert_eq!(u16::from_be_bytes([req[4], req[5]]), 6881);
        assert_eq!(u32::from_be_bytes([req[8], req[9], req[10], req[11]]), 3600);

        let mut resp = [0u8; 16];
        resp[1] = 130;
        resp[8..10].copy_from_slice(&6881u16.to_be_bytes());
        resp[10..12].copy_from_slice(&6881u16.to_be_bytes());
        resp[12..16].copy_from_slice(&3600u32.to_be_bytes());
        let parsed = decode_natpmp_map_response(&resp).unwrap();
        assert_eq!(parsed.opcode, 130);
        assert_eq!(parsed.result_code, 0);
        assert_eq!(parsed.external_port, 6881);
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
}
