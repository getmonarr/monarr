use monarr_kernel::TokenBucket;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use tokio::net::UdpSocket;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

pub const SSDP_MULTICAST_ADDR: Ipv4Addr = Ipv4Addr::new(239, 255, 255, 250);
pub const SSDP_PORT: u16 = 1900;

/// Build a standards-compliant SSDP `M-SEARCH` response for Monarr's virtual HDHomeRun tuner.
pub fn build_ssdp_response(base_url: &str, device_id: &str, search_target: &str) -> String {
    let clean_base = base_url
        .trim_end_matches('/')
        .replace(['\r', '\n', '\0'], "");
    let clean_dev = device_id.replace(['\r', '\n', '\0'], "");
    let location = format!("{clean_base}/hdhr/device.xml");
    let raw_st = search_target.trim().replace(['\r', '\n', '\0'], "");
    let lower = raw_st.to_ascii_lowercase();
    let st = if raw_st.is_empty()
        || lower == "ssdp:all"
        || !matches!(
            lower.as_str(),
            "upnp:rootdevice"
                | "urn:schemas-upnp-org:device:mediaserver:1"
                | "urn:schemas-atsc-org:device:tv:1"
                | "urn:schemas-hdhomerun-org:device:tuner:1"
        ) {
        "upnp:rootdevice"
    } else {
        raw_st.as_str()
    };
    format!(
        "HTTP/1.1 200 OK\r\n\
         CACHE-CONTROL: max-age=1800\r\n\
         EXT:\r\n\
         LOCATION: {location}\r\n\
         SERVER: Monarr/1.0 UPnP/1.0 HDHomeRun/1.0\r\n\
         ST: {st}\r\n\
         USN: uuid:monarr-hdhr-{clean_dev}::{st}\r\n\r\n"
    )
}

/// Inspect an incoming UDP SSDP packet and return the matched `ST` if it is a valid `M-SEARCH`
/// targeting UPnP root devices or HDHomeRun/MediaServer devices (strict allowlist).
pub fn match_ssdp_msearch(packet: &str) -> Option<String> {
    let first = packet.lines().next()?.trim();
    if !first.starts_with("M-SEARCH ") {
        return None;
    }
    let mut st = None;
    for line in packet.lines().skip(1) {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("ST") {
                st = Some(v.trim().to_string());
                break;
            }
        }
    }
    let target = st?;
    if target.contains(['\r', '\n', '\0']) {
        return None;
    }
    let lower = target.to_ascii_lowercase();
    match lower.as_str() {
        "ssdp:all"
        | "upnp:rootdevice"
        | "urn:schemas-upnp-org:device:mediaserver:1"
        | "urn:schemas-atsc-org:device:tv:1"
        | "urn:schemas-hdhomerun-org:device:tuner:1" => Some(target),
        _ => None,
    }
}

/// Opt-in pure-Rust UDP SSDP responder (`239.255.255.250:1900`), rate-limited to `<=10 resp/s`.
pub async fn run_ssdp_responder(base_url: String, device_id: String, cancel: CancellationToken) {
    let bind_addr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, SSDP_PORT));
    let sock = match bind_reusable_ssdp_socket(bind_addr) {
        Ok(s) => s,
        Err(e) => {
            warn!(error = %e, "failed binding SSDP UDP socket 0.0.0.0:1900 (non-fatal)");
            return;
        }
    };
    if let Err(e) = sock.join_multicast_v4(SSDP_MULTICAST_ADDR, Ipv4Addr::UNSPECIFIED) {
        warn!(error = %e, "failed joining SSDP multicast 239.255.255.250 (non-fatal)");
    }

    // Hard cap at 10 responses per second (600/min, burst 10) to prevent amplification abuse.
    let rate_limiter = TokenBucket::new(600, 10);
    let mut buf = [0u8; 2048];
    debug!(device_id = %device_id, "HDHomeRun SSDP responder active on 239.255.255.250:1900");

    loop {
        tokio::select! {
            _ = cancel.cancelled() => break,
            recv = sock.recv_from(&mut buf) => {
                let Ok((n, peer)) = recv else {
                    continue;
                };
                // Only respond to private/loopback LAN peers.
                let is_lan = match peer.ip() {
                    std::net::IpAddr::V4(v4) => v4.is_private() || v4.is_loopback(),
                    std::net::IpAddr::V6(v6) => v6.is_loopback(),
                };
                if !is_lan {
                    continue;
                }
                let text = String::from_utf8_lossy(&buf[..n]);
                if let Some(st) = match_ssdp_msearch(&text) {
                    if rate_limiter.try_acquire().is_ok() {
                        let resp = build_ssdp_response(&base_url, &device_id, &st);
                        let _ = sock.send_to(resp.as_bytes(), peer).await;
                    }
                }
            }
        }
    }
}

fn bind_reusable_ssdp_socket(bind_addr: SocketAddr) -> std::io::Result<UdpSocket> {
    let std_sock = std::net::UdpSocket::bind(bind_addr)?;
    std_sock.set_nonblocking(true)?;
    UdpSocket::from_std(std_sock)
}
