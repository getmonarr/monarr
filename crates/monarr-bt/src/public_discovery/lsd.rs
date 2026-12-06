use monarr_core::{MonarrError, Result};
use rand::Rng;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use tokio::net::UdpSocket;

/// BEP-14 Local Service Discovery IPv4 multicast address (`239.192.152.143`).
pub const LSD_MULTICAST_V4: Ipv4Addr = Ipv4Addr::new(239, 192, 152, 143);

/// BEP-14 Local Service Discovery IPv6 site-local multicast address (`[ff15::efc0:988f]`).
pub const LSD_MULTICAST_V6: Ipv6Addr = Ipv6Addr::new(0xff15, 0, 0, 0, 0, 0, 0xefc0, 0x988f);

/// BEP-14 standard UDP multicast port (`6771`).
pub const LSD_PORT: u16 = 6771;

/// Maximum accepted LSD UDP datagram size (bounded memory invariant).
pub const MAX_LSD_PACKET_BYTES: usize = 8192;

/// Maximum number of `Infohash` headers accepted in a single BEP-14 datagram.
pub const MAX_LSD_INFOHASHES_PER_PACKET: usize = 32;

const LSD_REQUEST_LINE: &str = "BT-SEARCH * HTTP/1.1";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LsdAnnouncement {
    pub host: String,
    pub port: u16,
    pub info_hashes: Vec<[u8; 20]>,
    pub cookie: Option<String>,
}

impl LsdAnnouncement {
    pub fn primary_info_hash(&self) -> Option<[u8; 20]> {
        self.info_hashes.first().copied()
    }
}

/// Generate a random 16-character hex cookie for BEP-14 loop prevention.
pub fn generate_lsd_cookie() -> String {
    let mut bytes = [0u8; 8];
    rand::thread_rng().fill(&mut bytes);
    hex::encode(bytes)
}

/// Hard BEP-27 guard: LSD is strictly forbidden for private torrents or under strict private mode.
pub fn enforce_lsd_bep27_guard(is_private: bool, strict_private_mode: bool) -> Result<()> {
    if is_private || strict_private_mode {
        return Err(MonarrError::Policy(
            "BEP-27 violation: Local Service Discovery (LSD) is strictly forbidden for private torrents"
                .into(),
        ));
    }
    Ok(())
}

/// Encode a single-infohash BEP-14 `BT-SEARCH * HTTP/1.1` packet.
///
/// Enforces a hard BEP-27 guard: returns `Err(MonarrError::Policy(..))` if `is_private == true`.
pub fn encode_lsd_announce(
    port: u16,
    info_hash: &[u8; 20],
    cookie: &str,
    is_private: bool,
) -> Result<Vec<u8>> {
    encode_lsd_announce_to_host(
        &format!("{LSD_MULTICAST_V4}:{LSD_PORT}"),
        port,
        &[(*info_hash, is_private)],
        cookie,
    )
}

/// Encode a multi-infohash BEP-14 `BT-SEARCH * HTTP/1.1` packet.
///
/// Enforces a hard BEP-27 guard across every entry: if any torrent has `is_private == true`,
/// refuses to encode the packet.
pub fn encode_lsd_announce_multi(
    port: u16,
    info_hashes: &[([u8; 20], bool)],
    cookie: &str,
) -> Result<Vec<u8>> {
    encode_lsd_announce_to_host(
        &format!("{LSD_MULTICAST_V4}:{LSD_PORT}"),
        port,
        info_hashes,
        cookie,
    )
}

fn encode_lsd_announce_to_host(
    host: &str,
    port: u16,
    info_hashes: &[([u8; 20], bool)],
    cookie: &str,
) -> Result<Vec<u8>> {
    if port == 0 {
        return Err(MonarrError::Parse(
            "LSD listen port must be non-zero".into(),
        ));
    }
    if info_hashes.is_empty() {
        return Err(MonarrError::Parse(
            "LSD announce requires at least one info_hash".into(),
        ));
    }
    if info_hashes.len() > MAX_LSD_INFOHASHES_PER_PACKET {
        return Err(MonarrError::Policy(format!(
            "LSD announce info_hash count {} exceeds limit {}",
            info_hashes.len(),
            MAX_LSD_INFOHASHES_PER_PACKET
        )));
    }
    for &(_, is_private) in info_hashes {
        enforce_lsd_bep27_guard(is_private, false)?;
    }

    let trimmed_cookie = cookie.trim();
    if trimmed_cookie.is_empty() || trimmed_cookie.contains(['\r', '\n']) {
        return Err(MonarrError::Parse("invalid LSD cookie".into()));
    }
    let trimmed_host = host.trim();
    if trimmed_host.is_empty() || trimmed_host.contains(['\r', '\n']) {
        return Err(MonarrError::Parse("invalid LSD Host header".into()));
    }

    let mut out = String::with_capacity(128 + info_hashes.len() * 52);
    out.push_str(LSD_REQUEST_LINE);
    out.push_str("\r\nHost: ");
    out.push_str(trimmed_host);
    out.push_str("\r\nPort: ");
    out.push_str(&port.to_string());
    out.push_str("\r\n");
    for (hash, _) in info_hashes {
        out.push_str("Infohash: ");
        out.push_str(&hex::encode(hash));
        out.push_str("\r\n");
    }
    out.push_str("cookie: ");
    out.push_str(trimmed_cookie);
    out.push_str("\r\n\r\n");

    let bytes = out.into_bytes();
    if bytes.len() > MAX_LSD_PACKET_BYTES {
        return Err(MonarrError::Policy(
            "encoded LSD packet exceeds maximum datagram size".into(),
        ));
    }
    Ok(bytes)
}

/// Parse a raw BEP-14 `BT-SEARCH * HTTP/1.1` packet.
pub fn parse_lsd_packet(raw: &[u8]) -> Result<LsdAnnouncement> {
    if raw.len() > MAX_LSD_PACKET_BYTES {
        return Err(MonarrError::Parse(format!(
            "LSD packet size {} exceeds max {}",
            raw.len(),
            MAX_LSD_PACKET_BYTES
        )));
    }
    let text = std::str::from_utf8(raw)
        .map_err(|_| MonarrError::Parse("LSD packet is not valid UTF-8".into()))?;

    let mut lines = text.split('\n').map(|l| l.trim_end_matches('\r'));
    let request_line = lines
        .next()
        .map(str::trim)
        .ok_or_else(|| MonarrError::Parse("empty LSD packet".into()))?;
    if request_line != LSD_REQUEST_LINE {
        return Err(MonarrError::Parse(format!(
            "unexpected LSD request line '{request_line}'"
        )));
    }

    let mut host: Option<String> = None;
    let mut port: Option<u16> = None;
    let mut info_hashes: Vec<[u8; 20]> = Vec::new();
    let mut cookie: Option<String> = None;

    for line in lines {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            break;
        }
        let Some((name, value)) = trimmed.split_once(':') else {
            continue;
        };
        let key = name.trim().to_ascii_lowercase();
        let val = value.trim();
        match key.as_str() {
            "host" => {
                if !val.is_empty() {
                    host = Some(val.to_string());
                }
            }
            "port" => {
                let parsed: u16 = val
                    .parse()
                    .map_err(|_| MonarrError::Parse(format!("invalid LSD Port '{val}'")))?;
                if parsed == 0 {
                    return Err(MonarrError::Parse("LSD Port must be non-zero".into()));
                }
                port = Some(parsed);
            }
            "infohash" => {
                if info_hashes.len() >= MAX_LSD_INFOHASHES_PER_PACKET {
                    return Err(MonarrError::Parse(
                        "LSD packet exceeded max Infohash headers".into(),
                    ));
                }
                let raw_hash = hex::decode(val)
                    .map_err(|_| MonarrError::Parse("LSD Infohash is not valid hex".into()))?;
                if raw_hash.len() != 20 {
                    return Err(MonarrError::Parse(format!(
                        "LSD Infohash must be 20 bytes (40 hex chars), got {} bytes",
                        raw_hash.len()
                    )));
                }
                let mut hash = [0u8; 20];
                hash.copy_from_slice(&raw_hash);
                info_hashes.push(hash);
            }
            "cookie" => {
                if !val.is_empty() {
                    cookie = Some(val.to_string());
                }
            }
            _ => {}
        }
    }

    let host = host.ok_or_else(|| MonarrError::Parse("LSD packet missing Host header".into()))?;
    let port = port.ok_or_else(|| MonarrError::Parse("LSD packet missing Port header".into()))?;
    if info_hashes.is_empty() {
        return Err(MonarrError::Parse(
            "LSD packet missing Infohash header".into(),
        ));
    }

    Ok(LsdAnnouncement {
        host,
        port,
        info_hashes,
        cookie,
    })
}

/// Tracks our own BEP-14 cookie and provides loop-prevention filtering + hard BEP-27 enforcement.
#[derive(Debug, Clone)]
pub struct LsdCookieTracker {
    our_cookie: String,
    strict_private_mode: bool,
}

impl LsdCookieTracker {
    pub fn new(strict_private_mode: bool) -> Self {
        Self {
            our_cookie: generate_lsd_cookie(),
            strict_private_mode,
        }
    }

    pub fn with_cookie(cookie: impl Into<String>, strict_private_mode: bool) -> Result<Self> {
        let cookie = cookie.into();
        let trimmed = cookie.trim();
        if trimmed.is_empty() || trimmed.contains(['\r', '\n']) {
            return Err(MonarrError::Parse("invalid LSD self cookie".into()));
        }
        Ok(Self {
            our_cookie: trimmed.to_string(),
            strict_private_mode,
        })
    }

    pub fn cookie(&self) -> &str {
        &self.our_cookie
    }

    pub fn set_strict_private_mode(&mut self, enabled: bool) {
        self.strict_private_mode = enabled;
    }

    pub fn is_self_cookie(&self, remote_cookie: Option<&str>) -> bool {
        remote_cookie.is_some_and(|c| c.trim().eq_ignore_ascii_case(&self.our_cookie))
    }

    /// Parse an incoming datagram and return `Ok(None)` if it carries our own cookie (loop prevention)
    /// or if global strict private mode is active.
    pub fn parse_incoming(&self, raw: &[u8]) -> Result<Option<LsdAnnouncement>> {
        if self.strict_private_mode {
            return Ok(None);
        }
        let parsed = parse_lsd_packet(raw)?;
        if self.is_self_cookie(parsed.cookie.as_deref()) {
            return Ok(None);
        }
        Ok(Some(parsed))
    }
}

/// Bind a `tokio::net::UdpSocket` for BEP-14 LSD announcements/listening, optionally joining the
/// IPv4 multicast group.
pub async fn bind_lsd_socket(
    bind_addr: SocketAddr,
    join_multicast_v4: Option<(Ipv4Addr, Ipv4Addr)>,
) -> Result<UdpSocket> {
    let sock = UdpSocket::bind(bind_addr).await?;
    if let Some((group, iface)) = join_multicast_v4 {
        sock.join_multicast_v4(group, iface)?;
        let _ = sock.set_multicast_ttl_v4(1);
        let _ = sock.set_multicast_loop_v4(true);
    }
    Ok(sock)
}

/// Stateful BEP-14 LSD announcer/listener bound to a `tokio::net::UdpSocket` with self-cookie
/// filtering and mandatory BEP-27 private-torrent enforcement.
#[derive(Debug, Clone)]
pub struct LsdPeerTransport {
    tracker: LsdCookieTracker,
    target: SocketAddr,
}

impl LsdPeerTransport {
    pub fn new(strict_private_mode: bool) -> Self {
        Self {
            tracker: LsdCookieTracker::new(strict_private_mode),
            target: SocketAddr::new(IpAddr::V4(LSD_MULTICAST_V4), LSD_PORT),
        }
    }

    pub fn with_target(
        target: SocketAddr,
        cookie: impl Into<String>,
        strict_private_mode: bool,
    ) -> Result<Self> {
        Ok(Self {
            tracker: LsdCookieTracker::with_cookie(cookie, strict_private_mode)?,
            target,
        })
    }

    pub fn cookie(&self) -> &str {
        self.tracker.cookie()
    }

    pub fn target(&self) -> SocketAddr {
        self.target
    }

    /// Guarded BEP-14 announce: hard-fails with `MonarrError::Policy` if `is_private == true`
    /// or `strict_private_mode == true`.
    pub async fn announce_torrent(
        &self,
        sock: &UdpSocket,
        listen_port: u16,
        info_hash: &[u8; 20],
        is_private: bool,
    ) -> Result<usize> {
        enforce_lsd_bep27_guard(is_private, self.tracker.strict_private_mode)?;
        let host = match self.target {
            SocketAddr::V4(v4) => v4.to_string(),
            SocketAddr::V6(v6) => format!("[{}]:{}", v6.ip(), v6.port()),
        };
        let pkt = encode_lsd_announce_to_host(
            &host,
            listen_port,
            &[(*info_hash, is_private)],
            self.tracker.cookie(),
        )?;
        let sent = sock.send_to(&pkt, self.target).await?;
        Ok(sent)
    }

    /// Guarded BEP-14 lookup check: hard-fails with `MonarrError::Policy` if `is_private == true`
    /// or `strict_private_mode == true`.
    pub fn verify_lookup_allowed(&self, is_private: bool) -> Result<()> {
        enforce_lsd_bep27_guard(is_private, self.tracker.strict_private_mode)
    }

    /// Receive a single LSD datagram into a bounded 8 KiB buffer, returning `Ok(None)` when the
    /// packet has our own cookie (loop prevention) or strict private mode is active.
    pub async fn recv_announcement(
        &self,
        sock: &UdpSocket,
    ) -> Result<Option<(SocketAddr, LsdAnnouncement)>> {
        let mut buf = [0u8; MAX_LSD_PACKET_BYTES];
        let (len, from) = sock.recv_from(&mut buf).await?;
        match self.tracker.parse_incoming(&buf[..len])? {
            Some(pkt) => Ok(Some((from, pkt))),
            None => Ok(None),
        }
    }
}

/// Spawn a public-only BEP-14 LSD announcer/receiver loop guarded by `strict_private_mode`,
/// `enable_lsd_public`, VPN/proxy kill-switches (`proxy_url`, `bind_interface`),
/// and per-torrent `policy.is_private` + `policy.lsd_enabled`.
///
/// Returns `Ok(true)` if the loop was spawned, or `Ok(false)` when gated off.
pub fn spawn_lsd_loop(
    cancel: tokio_util::sync::CancellationToken,
    strict_private_mode: std::sync::Arc<std::sync::atomic::AtomicBool>,
    entries: std::sync::Arc<
        tokio::sync::RwLock<
            std::collections::HashMap<String, std::sync::Arc<crate::swarm::TorrentRuntimeEntry>>,
        >,
    >,
    listen_port: u16,
    enable_lsd_public: bool,
    bind_interface: Option<&str>,
    proxy_url: Option<&str>,
) -> Result<bool> {
    use std::sync::atomic::Ordering;

    if !enable_lsd_public
        || strict_private_mode.load(Ordering::SeqCst)
        || cancel.is_cancelled()
        || listen_port == 0
        || crate::net_guard::non_empty_opt(proxy_url).is_some()
        || crate::net_guard::non_empty_opt(bind_interface).is_some()
    {
        return Ok(false);
    }

    tokio::spawn(async move {
        let std_sock = match std::net::UdpSocket::bind(SocketAddr::new(
            IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            LSD_PORT,
        ))
        .or_else(|_| {
            std::net::UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0))
        }) {
            Ok(s) => s,
            Err(_) => return,
        };
        if std_sock.set_nonblocking(true).is_err() {
            return;
        }
        let Ok(sock) = UdpSocket::from_std(std_sock) else {
            return;
        };
        let _ = sock.join_multicast_v4(LSD_MULTICAST_V4, Ipv4Addr::UNSPECIFIED);
        let _ = sock.set_multicast_ttl_v4(1);
        let _ = sock.set_multicast_loop_v4(false);

        let mut transport = LsdPeerTransport::new(false);
        let mut announce_tick = tokio::time::interval(tokio::time::Duration::from_secs(300));
        loop {
            if strict_private_mode.load(Ordering::SeqCst) || cancel.is_cancelled() {
                break;
            }
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = announce_tick.tick() => {
                    if strict_private_mode.load(Ordering::SeqCst) {
                        break;
                    }
                    let targets: Vec<([u8; 20], bool)> = {
                        let guard = entries.read().await;
                        guard
                            .values()
                            .filter_map(|e| {
                                let policy = e.policy();
                                let meta = e.metainfo_arc();
                                if !policy.is_private && policy.lsd_enabled && !meta.is_private {
                                    Some((meta.info_hash_v1, false))
                                } else {
                                    None
                                }
                            })
                            .take(MAX_LSD_INFOHASHES_PER_PACKET)
                            .collect()
                    };
                    if !targets.is_empty() {
                        if let Ok(pkt) = encode_lsd_announce_multi(
                            listen_port,
                            &targets,
                            transport.cookie(),
                        ) {
                            let _ = sock.send_to(&pkt, transport.target()).await;
                        }
                    }
                }
                res = transport.recv_announcement(&sock) => {
                    if strict_private_mode.load(Ordering::SeqCst) {
                        transport.tracker.set_strict_private_mode(true);
                        break;
                    }
                    if let Ok(Some((from, ann))) = res {
                        let peer_addr = SocketAddr::new(from.ip(), ann.port);
                        let guard = entries.read().await;
                        for raw_hash in &ann.info_hashes {
                            let hex_hash = hex::encode(raw_hash);
                            if let Some(entry) = guard.get(&hex_hash) {
                                let policy = entry.policy();
                                let meta = entry.metainfo_arc();
                                if !policy.is_private
                                    && policy.lsd_enabled
                                    && !meta.is_private
                                {
                                    entry.merge_peer_candidates_with_priority(
                                        &[peer_addr],
                                        listen_port,
                                        true,
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
    });
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_and_parse_lsd_packet_roundtrips() {
        let hash = [0xab; 20];
        let cookie = "deadbeefcafebabe";
        let raw = encode_lsd_announce(51413, &hash, cookie, false).unwrap();
        let text = std::str::from_utf8(&raw).unwrap();
        assert!(text.starts_with("BT-SEARCH * HTTP/1.1\r\n"));
        assert!(text.contains("Host: 239.192.152.143:6771\r\n"));
        assert!(text.contains("Port: 51413\r\n"));
        assert!(text.contains(&format!("Infohash: {}\r\n", hex::encode(hash))));
        assert!(text.contains("cookie: deadbeefcafebabe\r\n"));
        assert!(text.ends_with("\r\n\r\n"));

        let parsed = parse_lsd_packet(&raw).unwrap();
        assert_eq!(parsed.host, "239.192.152.143:6771");
        assert_eq!(parsed.port, 51413);
        assert_eq!(parsed.info_hashes, vec![hash]);
        assert_eq!(parsed.cookie.as_deref(), Some(cookie));
        assert_eq!(parsed.primary_info_hash(), Some(hash));
    }

    #[test]
    fn self_cookie_packet_is_ignored() {
        let hash = [0x42; 20];
        let tracker = LsdCookieTracker::new(false);
        let self_pkt = encode_lsd_announce(6881, &hash, tracker.cookie(), false).unwrap();
        assert_eq!(tracker.parse_incoming(&self_pkt).unwrap(), None);

        let upper_cookie_pkt =
            encode_lsd_announce(6881, &hash, &tracker.cookie().to_ascii_uppercase(), false)
                .unwrap();
        assert_eq!(tracker.parse_incoming(&upper_cookie_pkt).unwrap(), None);

        let peer_pkt = encode_lsd_announce(6882, &hash, "0011223344556677", false).unwrap();
        let accepted = tracker.parse_incoming(&peer_pkt).unwrap().unwrap();
        assert_eq!(accepted.port, 6882);
        assert_eq!(accepted.info_hashes, vec![hash]);
    }

    #[test]
    fn bep27_private_torrent_hard_refused_in_encoder_and_multi() {
        let hash = [0x99; 20];
        let err = encode_lsd_announce(51413, &hash, "abcdef01", true).unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)));

        let err_multi =
            encode_lsd_announce_multi(51413, &[([0x11; 20], false), (hash, true)], "abcdef01")
                .unwrap_err();
        assert!(matches!(err_multi, MonarrError::Policy(_)));
    }

    #[tokio::test]
    async fn udp_transport_ignores_self_cookie_accepts_peer_and_refuses_private() {
        let listener = bind_lsd_socket("127.0.0.1:0".parse().unwrap(), None)
            .await
            .unwrap();
        let listener_addr = listener.local_addr().unwrap();

        let sender_sock = bind_lsd_socket("127.0.0.1:0".parse().unwrap(), None)
            .await
            .unwrap();

        let receiver_transport =
            LsdPeerTransport::with_target(listener_addr, "1111222233334444", false).unwrap();
        let same_cookie_sender =
            LsdPeerTransport::with_target(listener_addr, "1111222233334444", false).unwrap();
        let peer_sender =
            LsdPeerTransport::with_target(listener_addr, "aaaa222233334444", false).unwrap();

        let hash = [0x55; 20];
        // Hard BEP-27 refusal on private torrent before any UDP send.
        let private_err = peer_sender
            .announce_torrent(&sender_sock, 6881, &hash, true)
            .await
            .unwrap_err();
        assert!(matches!(private_err, MonarrError::Policy(_)));
        assert!(matches!(
            peer_sender.verify_lookup_allowed(true),
            Err(MonarrError::Policy(_))
        ));

        // Self-cookie datagram is silently dropped by receiver.
        same_cookie_sender
            .announce_torrent(&sender_sock, 6881, &hash, false)
            .await
            .unwrap();
        let first = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            receiver_transport.recv_announcement(&listener),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(first, None);

        // Peer datagram with distinct cookie is accepted.
        peer_sender
            .announce_torrent(&sender_sock, 51413, &hash, false)
            .await
            .unwrap();
        let second = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            receiver_transport.recv_announcement(&listener),
        )
        .await
        .unwrap()
        .unwrap()
        .expect("expected peer LSD announcement");
        assert_eq!(second.1.port, 51413);
        assert_eq!(second.1.info_hashes, vec![hash]);
        assert_eq!(second.1.cookie.as_deref(), Some("aaaa222233334444"));
    }

    #[test]
    fn rejects_oversized_and_malformed_lsd_packets() {
        let oversized = vec![b'A'; MAX_LSD_PACKET_BYTES + 1];
        assert!(matches!(
            parse_lsd_packet(&oversized),
            Err(MonarrError::Parse(_))
        ));

        let bad_hash = b"BT-SEARCH * HTTP/1.1\r\nHost: 239.192.152.143:6771\r\nPort: 6881\r\nInfohash: zzzz\r\n\r\n";
        assert!(matches!(
            parse_lsd_packet(bad_hash),
            Err(MonarrError::Parse(_))
        ));

        let zero_port = b"BT-SEARCH * HTTP/1.1\r\nHost: 239.192.152.143:6771\r\nPort: 0\r\nInfohash: 0101010101010101010101010101010101010101\r\n\r\n";
        assert!(matches!(
            parse_lsd_packet(zero_port),
            Err(MonarrError::Parse(_))
        ));
    }

    #[tokio::test]
    async fn spawn_lsd_loop_refuses_when_disabled_or_vpn_proxy_kill_switch_active() {
        let cancel = tokio_util::sync::CancellationToken::new();
        let strict = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let entries = std::sync::Arc::new(tokio::sync::RwLock::new(std::collections::HashMap::new()));

        assert!(
            !spawn_lsd_loop(
                cancel.clone(),
                std::sync::Arc::clone(&strict),
                std::sync::Arc::clone(&entries),
                6881,
                false,
                None,
                None,
            )
            .unwrap(),
            "LSD must not spawn when enable_lsd_public is false"
        );
        assert!(
            !spawn_lsd_loop(
                cancel.clone(),
                std::sync::Arc::clone(&strict),
                std::sync::Arc::clone(&entries),
                6881,
                true,
                None,
                Some("socks5h://127.0.0.1:1080"),
            )
            .unwrap(),
            "LSD must not spawn when proxy_url kill-switch is active"
        );
        assert!(
            !spawn_lsd_loop(
                cancel,
                strict,
                entries,
                6881,
                true,
                Some("wg0"),
                None,
            )
            .unwrap(),
            "LSD must not spawn when bind_interface kill-switch is active"
        );
    }
}
