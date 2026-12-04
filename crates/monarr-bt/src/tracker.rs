use crate::bencode::{decode, BencodeValue};
use chrono::{DateTime, Utc};
use monarr_core::{redact_url_secrets, MonarrError, Result};
use percent_encoding::{percent_encode, AsciiSet, NON_ALPHANUMERIC};
use rand::Rng;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::{Duration, Instant};
use tokio::net::UdpSocket;

/// RFC-3986 unreserved characters (`A-Z a-z 0-9 - . _ ~`) left unencoded in tracker query strings
/// so Peer-IDs like `-MN0100-...` match Gazelle/Ocelot regex expectations literally.
const RFC3986_UNRESERVED: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnnounceEvent {
    None,
    Started,
    Completed,
    Stopped,
}

impl AnnounceEvent {
    pub fn as_str(&self) -> Option<&'static str> {
        match self {
            Self::None => None,
            Self::Started => Some("started"),
            Self::Completed => Some("completed"),
            Self::Stopped => Some("stopped"),
        }
    }

    pub fn udp_code(&self) -> u32 {
        match self {
            Self::None => 0,
            Self::Completed => 1,
            Self::Started => 2,
            Self::Stopped => 3,
        }
    }
}

#[derive(Debug, Clone)]
pub struct AnnounceParams {
    pub announce_url: String,
    pub info_hash: [u8; 20],
    pub peer_id: [u8; 20],
    pub port: u16,
    pub uploaded: u64,
    pub downloaded: u64,
    pub left: u64,
    pub event: AnnounceEvent,
    pub numwant: u32,
    pub key: Option<String>,
}

pub fn generate_session_key() -> String {
    let val: u32 = rand::thread_rng().gen();
    format!("{val:08X}")
}

#[derive(Debug, Clone)]
pub struct PreparedAnnounce {
    pub uploaded: u64,
    pub downloaded: u64,
    pub left: u64,
    pub event: AnnounceEvent,
    pub numwant: u32,
    pub key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnnounceTelemetryRecord {
    pub at: DateTime<Utc>,
    pub tracker_host: String,
    pub event: String,
    pub uploaded: u64,
    pub downloaded: u64,
    pub left: u64,
    pub numwant: u32,
    pub key: String,
    pub ok: bool,
    pub latency_ms: u64,
    pub peers_returned: usize,
    pub seeders: Option<u32>,
    pub leechers: Option<u32>,
    pub interval: Option<u64>,
    pub min_interval: Option<u64>,
    pub error: Option<String>,
}

#[derive(Debug, Clone)]
pub struct TrackerSession {
    pub session_key: String,
    pub session_started: bool,
    pub completed_sent: bool,
    pub completed_fire_count: u32,
    pub pending_started: bool,
    pub pending_completed: bool,
    pub pending_stopped: bool,
    pub session_uploaded: u64,
    pub session_downloaded: u64,
    pub interval_secs: u64,
    pub min_interval_secs: u64,
    pub consecutive_failures: u32,
    pub last_announce_at: Option<Instant>,
    pub next_announce_at: Option<Instant>,
    pub tier_index: usize,
    pub recent_announces: VecDeque<AnnounceTelemetryRecord>,
}

impl TrackerSession {
    pub fn new(completed_sent: bool) -> Self {
        Self {
            session_key: generate_session_key(),
            session_started: false,
            completed_sent,
            completed_fire_count: u32::from(completed_sent),
            pending_started: false,
            pending_completed: false,
            pending_stopped: false,
            session_uploaded: 0,
            session_downloaded: 0,
            interval_secs: 1800,
            min_interval_secs: 60,
            consecutive_failures: 0,
            last_announce_at: None,
            next_announce_at: None,
            tier_index: 0,
            recent_announces: VecDeque::with_capacity(20),
        }
    }

    pub fn record_downloaded(&mut self, delta: u64) {
        self.session_downloaded = self.session_downloaded.saturating_add(delta);
    }

    pub fn record_uploaded(&mut self, delta: u64) {
        self.session_uploaded = self.session_uploaded.saturating_add(delta);
    }

    /// Pure read-only announce planning: never mutates `session_started`, `completed_sent`,
    /// or session counters before the network announce actually succeeds.
    pub fn plan_announce(
        &self,
        event: AnnounceEvent,
        left: u64,
        is_seeding: bool,
        now: Instant,
        force_ignore_min_interval: bool,
    ) -> Option<PreparedAnnounce> {
        match event {
            AnnounceEvent::Completed => {
                if self.completed_sent || !self.session_started {
                    return None;
                }
            }
            AnnounceEvent::None => {
                if !force_ignore_min_interval {
                    if let Some(last) = self.last_announce_at {
                        if now.saturating_duration_since(last).as_secs() < self.min_interval_secs {
                            return None;
                        }
                    }
                }
            }
            AnnounceEvent::Stopped => {
                if !self.session_started && !self.pending_stopped {
                    return None;
                }
            }
            AnnounceEvent::Started => {}
        }

        let numwant = match event {
            AnnounceEvent::Stopped => 0,
            AnnounceEvent::Started | AnnounceEvent::Completed | AnnounceEvent::None => {
                if is_seeding {
                    0
                } else {
                    50
                }
            }
        };

        Some(PreparedAnnounce {
            uploaded: self.session_uploaded,
            downloaded: self.session_downloaded,
            left,
            event,
            numwant,
            key: self.session_key.clone(),
        })
    }

    fn push_telemetry(&mut self, rec: AnnounceTelemetryRecord) {
        while self.recent_announces.len() >= 20 {
            self.recent_announces.pop_front();
        }
        self.recent_announces.push_back(rec);
    }

    pub fn commit_announce_success(
        &mut self,
        announce_url: &str,
        prepared: &PreparedAnnounce,
        resp: &AnnounceResponse,
        latency_ms: u64,
        now: Instant,
    ) {
        let interval = resp.interval.clamp(60, 7200);
        self.interval_secs = interval;
        if let Some(min_i) = resp.min_interval {
            self.min_interval_secs = min_i.clamp(1, interval);
        }
        self.consecutive_failures = 0;
        self.last_announce_at = Some(now);

        match prepared.event {
            AnnounceEvent::Started => {
                self.session_started = true;
                self.pending_started = false;
                self.pending_stopped = false;
                self.next_announce_at = Some(now + Duration::from_secs(interval));
            }
            AnnounceEvent::Completed => {
                self.completed_sent = true;
                self.completed_fire_count = self.completed_fire_count.saturating_add(1);
                self.pending_completed = false;
                if self.session_started {
                    self.next_announce_at = Some(now + Duration::from_secs(interval));
                }
            }
            AnnounceEvent::Stopped => {
                self.session_started = false;
                self.pending_started = false;
                self.pending_completed = false;
                self.pending_stopped = false;
                self.session_uploaded = 0;
                self.session_downloaded = 0;
                self.next_announce_at = None;
            }
            AnnounceEvent::None => {
                if self.session_started {
                    self.next_announce_at = Some(now + Duration::from_secs(interval));
                }
            }
        }

        let host = url::Url::parse(announce_url)
            .ok()
            .and_then(|u| u.host_str().map(str::to_ascii_lowercase))
            .unwrap_or_else(|| "unknown".to_string());
        self.push_telemetry(AnnounceTelemetryRecord {
            at: Utc::now(),
            tracker_host: host,
            event: prepared.event.as_str().unwrap_or("periodic").to_string(),
            uploaded: prepared.uploaded,
            downloaded: prepared.downloaded,
            left: prepared.left,
            numwant: prepared.numwant,
            key: prepared.key.clone(),
            ok: true,
            latency_ms,
            peers_returned: resp.peers.len(),
            seeders: resp.complete,
            leechers: resp.incomplete,
            interval: Some(resp.interval),
            min_interval: resp.min_interval,
            error: resp.warning_message.clone(),
        });
    }

    pub fn commit_announce_failure(
        &mut self,
        announce_url: &str,
        prepared: &PreparedAnnounce,
        err: &str,
        latency_ms: u64,
        now: Instant,
    ) {
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        self.last_announce_at = Some(now);
        match prepared.event {
            AnnounceEvent::Started => {
                self.pending_started = true;
            }
            AnnounceEvent::Completed => {
                self.pending_completed = true;
            }
            AnnounceEvent::Stopped => {
                self.session_started = false;
                self.pending_started = false;
                self.pending_completed = false;
                // Preserve unacknowledged session_uploaded/session_downloaded and retain stop-retry state.
                self.pending_stopped = true;
            }
            AnnounceEvent::None => {}
        }

        let base_backoff = match self.consecutive_failures {
            1 => 30,
            2 => 60,
            3 => 120,
            _ => 300,
        };
        let backoff_secs = if prepared.event == AnnounceEvent::None {
            base_backoff.max(self.min_interval_secs)
        } else {
            base_backoff
        };
        self.next_announce_at = Some(now + Duration::from_secs(backoff_secs));

        let host = url::Url::parse(announce_url)
            .ok()
            .and_then(|u| u.host_str().map(str::to_ascii_lowercase))
            .unwrap_or_else(|| "unknown".to_string());
        self.push_telemetry(AnnounceTelemetryRecord {
            at: Utc::now(),
            tracker_host: host,
            event: prepared.event.as_str().unwrap_or("periodic").to_string(),
            uploaded: prepared.uploaded,
            downloaded: prepared.downloaded,
            left: prepared.left,
            numwant: prepared.numwant,
            key: prepared.key.clone(),
            ok: false,
            latency_ms,
            peers_returned: 0,
            seeders: None,
            leechers: None,
            interval: None,
            min_interval: None,
            error: Some(redact_error_urls(err)),
        });
    }

    pub fn next_due_event(&self, now: Instant) -> Option<AnnounceEvent> {
        let next = self.next_announce_at?;
        if now < next {
            return None;
        }
        if self.pending_stopped {
            Some(AnnounceEvent::Stopped)
        } else if self.pending_started && !self.session_started {
            Some(AnnounceEvent::Started)
        } else if self.pending_completed && self.session_started && !self.completed_sent {
            Some(AnnounceEvent::Completed)
        } else if self.session_started {
            Some(AnnounceEvent::None)
        } else {
            None
        }
    }
}

#[derive(Debug, Clone)]
pub struct AnnounceResponse {
    pub interval: u64,
    pub min_interval: Option<u64>,
    pub complete: Option<u32>,
    pub incomplete: Option<u32>,
    pub peers: Vec<SocketAddr>,
    pub warning_message: Option<String>,
}

pub async fn announce(
    http: &Client,
    params: &AnnounceParams,
    timeout: Duration,
) -> Result<AnnounceResponse> {
    announce_with_guard(http, params, timeout, true, None, None, "Monarr/0.1.0").await
}

pub async fn announce_with_guard(
    http: &Client,
    params: &AnnounceParams,
    timeout: Duration,
    ssrf_mitigation: bool,
    bind_interface: Option<&str>,
    proxy_url: Option<&str>,
    user_agent: &str,
) -> Result<AnnounceResponse> {
    crate::net_guard::validate_tracker_url(&params.announce_url, ssrf_mitigation)?;
    if params.announce_url.starts_with("udp://") {
        announce_udp(params, timeout, ssrf_mitigation, bind_interface, proxy_url).await
    } else if params.announce_url.starts_with("http://")
        || params.announce_url.starts_with("https://")
    {
        announce_http(http, params, timeout, ssrf_mitigation, bind_interface, proxy_url, user_agent).await
    } else {
        Err(MonarrError::Transfer {
            backend: "native_bt".into(),
            message: format!(
                "unsupported tracker scheme: {}",
                redact_url_secrets(&params.announce_url)
            ),
        })
    }
}

pub const MAX_TRACKER_RESPONSE_BYTES: usize = 4 * 1024 * 1024;

pub(crate) fn udp_bind_addr_for_target(target: SocketAddr) -> &'static str {
    match target {
        SocketAddr::V4(_) => "0.0.0.0:0",
        SocketAddr::V6(_) => "[::]:0",
    }
}

async fn read_http_body_capped(mut resp: reqwest::Response, max_bytes: usize) -> Result<Vec<u8>> {
    if let Some(len) = resp.content_length() {
        if len > max_bytes as u64 {
            return Err(MonarrError::Transfer {
                backend: "native_bt".into(),
                message: format!("tracker announce response exceeds {max_bytes} bytes limit"),
            });
        }
    }
    let initial_cap = resp
        .content_length()
        .and_then(|l| usize::try_from(l).ok())
        .map(|l| l.min(max_bytes))
        .unwrap_or(0);
    let mut raw = Vec::with_capacity(initial_cap);
    while let Some(chunk) = resp.chunk().await.map_err(|e| MonarrError::Transfer {
        backend: "native_bt".into(),
        message: e.to_string(),
    })? {
        if raw.len().saturating_add(chunk.len()) > max_bytes {
            return Err(MonarrError::Transfer {
                backend: "native_bt".into(),
                message: format!("tracker announce response exceeds {max_bytes} bytes limit"),
            });
        }
        raw.extend_from_slice(&chunk);
    }
    Ok(raw)
}

async fn announce_http(
    http: &Client,
    params: &AnnounceParams,
    timeout: Duration,
    ssrf_mitigation: bool,
    bind_interface: Option<&str>,
    proxy_url: Option<&str>,
    user_agent: &str,
) -> Result<AnnounceResponse> {
    let encoded_hash = percent_encode(&params.info_hash, RFC3986_UNRESERVED).to_string();
    let encoded_peer = percent_encode(&params.peer_id, RFC3986_UNRESERVED).to_string();

    let sep = if params.announce_url.contains('?') {
        "&"
    } else {
        "?"
    };
    let mut url = format!(
        "{}{sep}info_hash={encoded_hash}&peer_id={encoded_peer}&port={}&uploaded={}&downloaded={}&left={}&compact=1&no_peer_id=1&numwant={}",
        params.announce_url, params.port, params.uploaded, params.downloaded, params.left, params.numwant
    );
    if let Some(ref key) = params.key {
        url.push_str("&key=");
        url.push_str(key);
    }
    if let Some(ev) = params.event.as_str() {
        url.push_str("&event=");
        url.push_str(ev);
    }

    if let Some(proxy) = crate::net_guard::non_empty_opt(proxy_url) {
        if crate::net_guard::is_socks5_proxy(proxy) {
            let (status, raw) = crate::net_guard::http_get_via_socks5(
                proxy,
                &url,
                user_agent,
                timeout,
                bind_interface,
                ssrf_mitigation,
                MAX_TRACKER_RESPONSE_BYTES,
            )
            .await?;
            if !(200..300).contains(&status) {
                return Err(MonarrError::Transfer {
                    backend: "native_bt".into(),
                    message: format!(
                        "tracker HTTP {status} ({})",
                        redact_url_secrets(&params.announce_url)
                    ),
                });
            }
            return parse_http_announce_response(&raw);
        }
    }

    let resp = http
        .get(&url)
        .timeout(timeout)
        .send()
        .await
        .map_err(|e| MonarrError::Transfer {
            backend: "native_bt".into(),
            message: format!(
                "tracker announce failed ({}): {e}",
                redact_url_secrets(&params.announce_url)
            ),
        })?;

    if !resp.status().is_success() {
        return Err(MonarrError::Transfer {
            backend: "native_bt".into(),
            message: format!(
                "tracker HTTP {} ({})",
                resp.status(),
                redact_url_secrets(&params.announce_url)
            ),
        });
    }

    let raw = read_http_body_capped(resp, MAX_TRACKER_RESPONSE_BYTES).await?;
    parse_http_announce_response(&raw)
}

/// Decode BEP-23 compact IPv4 peers (6 bytes per peer: 4-byte IPv4 + 2-byte big-endian port).
/// Safely ignores any truncated trailing bytes without panicking.
pub fn parse_compact_peers_v4(compact: &[u8]) -> Vec<SocketAddr> {
    let mut peers = Vec::with_capacity(compact.len() / 6);
    for chunk in compact.chunks_exact(6) {
        let ip = Ipv4Addr::new(chunk[0], chunk[1], chunk[2], chunk[3]);
        let port = u16::from_be_bytes([chunk[4], chunk[5]]);
        if port > 0 && !ip.is_unspecified() {
            peers.push(SocketAddr::new(IpAddr::V4(ip), port));
        }
    }
    peers
}

/// Decode BEP-7 / BEP-23 compact IPv6 peers (18 bytes per peer: 16-byte big-endian IPv6 + 2-byte big-endian port).
/// Safely ignores any truncated trailing bytes without panicking.
pub fn parse_compact_peers_v6(compact: &[u8]) -> Vec<SocketAddr> {
    let mut peers = Vec::with_capacity(compact.len() / 18);
    for chunk in compact.chunks_exact(18) {
        let mut octets = [0u8; 16];
        octets.copy_from_slice(&chunk[..16]);
        let ip = Ipv6Addr::from(octets);
        let port = u16::from_be_bytes([chunk[16], chunk[17]]);
        if port > 0 && !ip.is_unspecified() {
            peers.push(SocketAddr::new(IpAddr::V6(ip), port));
        }
    }
    peers
}

pub fn parse_http_announce_response(raw: &[u8]) -> Result<AnnounceResponse> {
    let val = decode(raw)?;
    if !matches!(val, BencodeValue::Dict(_)) {
        return Err(MonarrError::Parse(
            "tracker announce response is not a bencode dict".into(),
        ));
    }
    if let Some(failure) = val
        .dict_get("failure reason")
        .and_then(BencodeValue::as_str)
    {
        return Err(MonarrError::Transfer {
            backend: "native_bt".into(),
            message: format!("tracker failure: {failure}"),
        });
    }

    let interval = val
        .dict_get("interval")
        .and_then(BencodeValue::as_int)
        .and_then(|v| u64::try_from(v).ok())
        .unwrap_or(1800);
    let min_interval = val
        .dict_get("min interval")
        .and_then(BencodeValue::as_int)
        .and_then(|v| u64::try_from(v).ok());
    let complete = val
        .dict_get("complete")
        .and_then(BencodeValue::as_int)
        .and_then(|v| u32::try_from(v).ok());
    let incomplete = val
        .dict_get("incomplete")
        .and_then(BencodeValue::as_int)
        .and_then(|v| u32::try_from(v).ok());
    let warning_message = val
        .dict_get("warning message")
        .and_then(BencodeValue::as_str)
        .map(ToOwned::to_owned);

    let mut peers = Vec::new();
    if let Some(p) = val.dict_get("peers") {
        match p {
            BencodeValue::Bytes(compact) => {
                peers.extend(parse_compact_peers_v4(compact));
            }
            BencodeValue::List(list) => {
                for item in list {
                    if let (Some(ip_s), Some(port)) = (
                        item.dict_get("ip").and_then(BencodeValue::as_str),
                        item.dict_get("port")
                            .and_then(BencodeValue::as_int)
                            .and_then(|v| u16::try_from(v).ok()),
                    ) {
                        if let Ok(ip) = ip_s.parse::<IpAddr>() {
                            if port > 0 && !ip.is_unspecified() {
                                peers.push(SocketAddr::new(ip, port));
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
    if let Some(compact6) = val.dict_get("peers6").and_then(BencodeValue::as_bytes) {
        peers.extend(parse_compact_peers_v6(compact6));
    }

    Ok(AnnounceResponse {
        interval,
        min_interval,
        complete,
        incomplete,
        peers,
        warning_message,
    })
}

fn parse_udp_error_packet(buf: &[u8], expected_tx: u32) -> Option<String> {
    if buf.len() < 8 {
        return None;
    }
    let action = u32::from_be_bytes(buf[0..4].try_into().ok()?);
    let tx = u32::from_be_bytes(buf[4..8].try_into().ok()?);
    if action == 3 && tx == expected_tx {
        let msg = String::from_utf8_lossy(&buf[8..]).trim().to_string();
        Some(if msg.is_empty() {
            "tracker returned unspecified BEP-15 error".to_string()
        } else {
            msg
        })
    } else {
        None
    }
}

async fn udp_send_recv_with_retry(
    sock: &UdpSocket,
    req: &[u8],
    expected_tx: u32,
    timeout: Duration,
    phase: &str,
) -> Result<Vec<u8>> {
    const MAX_ATTEMPTS: usize = 3;
    let total_budget = timeout.max(Duration::from_millis(50));
    let overall_deadline = tokio::time::Instant::now() + total_budget;
    let mut resp_buf = [0u8; 2048];

    for attempt in 0..MAX_ATTEMPTS {
        let now = tokio::time::Instant::now();
        if now >= overall_deadline {
            break;
        }
        sock.send(req).await?;
        let remaining = overall_deadline.saturating_duration_since(now);
        let attempt_budget = if attempt + 1 == MAX_ATTEMPTS {
            remaining
        } else {
            (total_budget / MAX_ATTEMPTS as u32)
                .max(Duration::from_millis(50))
                .min(remaining)
        };
        let attempt_deadline = now + attempt_budget;

        loop {
            let cur = tokio::time::Instant::now();
            if cur >= attempt_deadline {
                break;
            }
            let wait_for = attempt_deadline.saturating_duration_since(cur);
            match tokio::time::timeout(wait_for, sock.recv(&mut resp_buf)).await {
                Ok(Ok(n)) => {
                    if let Some(err_msg) = parse_udp_error_packet(&resp_buf[..n], expected_tx) {
                        return Err(MonarrError::Transfer {
                            backend: "native_bt".into(),
                            message: format!("udp tracker {phase} error: {err_msg}"),
                        });
                    }
                    if n >= 8 {
                        let resp_tx =
                            u32::from_be_bytes(resp_buf[4..8].try_into().unwrap_or([0; 4]));
                        if resp_tx != expected_tx {
                            continue;
                        }
                    }
                    return Ok(resp_buf[..n].to_vec());
                }
                Ok(Err(e)) => return Err(e.into()),
                Err(_) => break,
            }
        }
    }

    Err(MonarrError::Transfer {
        backend: "native_bt".into(),
        message: format!("udp tracker {phase} timed out after {MAX_ATTEMPTS} attempts"),
    })
}

/// BEP-15 UDP tracker announce (connect -> announce) with bounded retransmit retries.
async fn announce_udp(
    params: &AnnounceParams,
    timeout: Duration,
    ssrf_mitigation: bool,
    bind_interface: Option<&str>,
    proxy_url: Option<&str>,
) -> Result<AnnounceResponse> {
    if crate::net_guard::non_empty_opt(proxy_url).is_some() {
        return Err(MonarrError::Policy(
            "UDP tracker announce blocked while proxy_url kill-switch is active".into(),
        ));
    }
    let parsed = crate::net_guard::validate_tracker_url(&params.announce_url, ssrf_mitigation)?;
    let _host = parsed.host_str().ok_or_else(|| MonarrError::Transfer {
        backend: "native_bt".into(),
        message: "udp tracker missing host".into(),
    })?;
    let port = parsed.port().unwrap_or(80);
    let targets: Vec<SocketAddr> = match parsed.host() {
        Some(url::Host::Ipv4(ip)) => vec![SocketAddr::new(IpAddr::V4(ip), port)],
        Some(url::Host::Ipv6(ip)) => vec![SocketAddr::new(IpAddr::V6(ip), port)],
        Some(url::Host::Domain(dom)) => tokio::net::lookup_host((dom, port)).await?.collect(),
        None => {
            return Err(MonarrError::Transfer {
                backend: "native_bt".into(),
                message: "udp tracker missing host".into(),
            });
        }
    };
    let targets = crate::net_guard::validate_resolved_tracker_addrs(&targets, ssrf_mitigation)?;
    let mut connected: Option<(UdpSocket, SocketAddr)> = None;
    let mut last_err: Option<std::io::Error> = None;
    for target in targets {
        let bind_addr: SocketAddr = udp_bind_addr_for_target(target)
            .parse()
            .expect("valid udp bind addr");
        match crate::net_guard::bind_udp_socket(bind_addr, bind_interface) {
            Ok(s) => match s.connect(target).await {
                Ok(()) => {
                    connected = Some((s, target));
                    break;
                }
                Err(e) => last_err = Some(e),
            },
            Err(e) => {
                if crate::net_guard::non_empty_opt(bind_interface).is_some() {
                    return Err(e);
                }
                last_err = Some(std::io::Error::other(e.to_string()));
            }
        }
    }
    let (sock, target_addr) = match connected {
        Some(pair) => pair,
        None => {
            return Err(last_err
                .unwrap_or_else(|| {
                    std::io::Error::new(std::io::ErrorKind::AddrNotAvailable, "udp connect failed")
                })
                .into());
        }
    };

    let tx_id: u32 = rand::thread_rng().gen();
    let mut connect_req = [0u8; 16];
    connect_req[0..8].copy_from_slice(&0x417_2710_1980u64.to_be_bytes());
    connect_req[8..12].copy_from_slice(&0u32.to_be_bytes()); // action = connect
    connect_req[12..16].copy_from_slice(&tx_id.to_be_bytes());

    let conn_resp =
        udp_send_recv_with_retry(&sock, &connect_req, tx_id, timeout, "connect").await?;
    if conn_resp.len() < 16 {
        return Err(MonarrError::Transfer {
            backend: "native_bt".into(),
            message: "udp connect response too short".into(),
        });
    }
    let resp_action = u32::from_be_bytes(conn_resp[0..4].try_into().unwrap_or([0; 4]));
    let resp_tx = u32::from_be_bytes(conn_resp[4..8].try_into().unwrap_or([0; 4]));
    if resp_action != 0 || resp_tx != tx_id {
        return Err(MonarrError::Transfer {
            backend: "native_bt".into(),
            message: "udp connect action/tx mismatch".into(),
        });
    }
    let conn_id = u64::from_be_bytes(conn_resp[8..16].try_into().unwrap_or([0; 8]));

    let tx_id2: u32 = rand::thread_rng().gen();
    let key: u32 = params
        .key
        .as_deref()
        .and_then(|s| u32::from_str_radix(s, 16).ok())
        .unwrap_or_else(|| rand::thread_rng().gen());
    let mut ann_req = [0u8; 98];
    ann_req[0..8].copy_from_slice(&conn_id.to_be_bytes());
    ann_req[8..12].copy_from_slice(&1u32.to_be_bytes()); // action = announce
    ann_req[12..16].copy_from_slice(&tx_id2.to_be_bytes());
    ann_req[16..36].copy_from_slice(&params.info_hash);
    ann_req[36..56].copy_from_slice(&params.peer_id);
    ann_req[56..64].copy_from_slice(&params.downloaded.to_be_bytes());
    ann_req[64..72].copy_from_slice(&params.left.to_be_bytes());
    ann_req[72..80].copy_from_slice(&params.uploaded.to_be_bytes());
    ann_req[80..84].copy_from_slice(&params.event.udp_code().to_be_bytes());
    ann_req[84..88].copy_from_slice(&0u32.to_be_bytes()); // IP = default
    ann_req[88..92].copy_from_slice(&key.to_be_bytes());
    ann_req[92..96].copy_from_slice(&(params.numwant as i32).to_be_bytes());
    ann_req[96..98].copy_from_slice(&params.port.to_be_bytes());

    let ann_resp = udp_send_recv_with_retry(&sock, &ann_req, tx_id2, timeout, "announce").await?;
    if ann_resp.len() < 20 {
        return Err(MonarrError::Transfer {
            backend: "native_bt".into(),
            message: "udp announce response too short".into(),
        });
    }
    let a2 = u32::from_be_bytes(ann_resp[0..4].try_into().unwrap_or([0; 4]));
    let tx2 = u32::from_be_bytes(ann_resp[4..8].try_into().unwrap_or([0; 4]));
    if a2 != 1 || tx2 != tx_id2 {
        return Err(MonarrError::Transfer {
            backend: "native_bt".into(),
            message: "udp announce response error".into(),
        });
    }
    let interval = u32::from_be_bytes(ann_resp[8..12].try_into().unwrap_or([0; 4])) as u64;
    let incomplete = u32::from_be_bytes(ann_resp[12..16].try_into().unwrap_or([0; 4]));
    let complete = u32::from_be_bytes(ann_resp[16..20].try_into().unwrap_or([0; 4]));

    let mut peers = Vec::new();
    if target_addr.is_ipv6() {
        peers.extend(parse_compact_peers_v6(&ann_resp[20..]));
    } else {
        for chunk in ann_resp[20..].chunks_exact(6) {
            let ip = Ipv4Addr::new(chunk[0], chunk[1], chunk[2], chunk[3]);
            let p = u16::from_be_bytes([chunk[4], chunk[5]]);
            if p > 0 {
                peers.push(SocketAddr::new(IpAddr::V4(ip), p));
            }
        }
    }

    Ok(AnnounceResponse {
        interval,
        min_interval: None,
        complete: Some(complete),
        incomplete: Some(incomplete),
        peers,
        warning_message: None,
    })
}

/// Redact secrets inside any embedded `http://`, `https://`, or `udp://` URLs
/// while preserving surrounding error diagnostics (HTTP status, timeout reason, etc.).
pub fn redact_error_urls(msg: &str) -> String {
    let mut out = String::with_capacity(msg.len());
    let mut rest = msg;
    while !rest.is_empty() {
        let lower = rest.to_ascii_lowercase();
        let next_pos = ["http://", "https://", "udp://"]
            .iter()
            .filter_map(|scheme| lower.find(scheme))
            .min();
        let Some(start) = next_pos else {
            out.push_str(rest);
            break;
        };
        out.push_str(&rest[..start]);
        let tail = &rest[start..];
        let end = tail
            .find(|c: char| c.is_whitespace() || matches!(c, ')' | ']' | '"' | '\'' | '<' | '>'))
            .unwrap_or(tail.len());
        out.push_str(&redact_url_secrets(&tail[..end]));
        rest = &tail[end..];
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redact_error_urls_preserves_prose_and_scrubs_passkeys() {
        let msg = "tracker announce failed (https://landof.tv/0123456789abcdef0123456789abcdef/announce?passkey=secret99&key=k1): connection timed out";
        let clean = redact_error_urls(msg);
        assert!(clean.starts_with("tracker announce failed (https://landof.tv/"));
        assert!(clean.ends_with(": connection timed out"));
        assert!(!clean.contains("0123456789abcdef"));
        assert!(!clean.contains("secret99"));
        assert!(!clean.contains("k1"));
        assert!(clean.contains("REDACTED"));
    }

    #[test]
    fn failed_periodic_announce_respects_min_interval_before_retry() {
        let mut session = TrackerSession::new(false);
        session.session_started = true;
        session.min_interval_secs = 90;
        let now = Instant::now();
        let planned = session
            .plan_announce(AnnounceEvent::None, 4096, false, now, true)
            .unwrap();
        session.commit_announce_failure(
            "https://tracker.example/announce",
            &planned,
            "http 503",
            5,
            now,
        );
        assert_eq!(session.next_due_event(now + Duration::from_secs(40)), None);
        let due_at = now + Duration::from_secs(91);
        assert_eq!(session.next_due_event(due_at), Some(AnnounceEvent::None));
        assert!(session
            .plan_announce(AnnounceEvent::None, 4096, false, due_at, false)
            .is_some());
    }

    #[test]
    fn plan_announce_skips_stopped_when_session_not_started() {
        let mut session = TrackerSession::new(false);
        let now = Instant::now();
        assert!(session
            .plan_announce(AnnounceEvent::Stopped, 1024, false, now, true)
            .is_none());

        session.session_started = true;
        let stopped = session.plan_announce(AnnounceEvent::Stopped, 1024, false, now, true);
        assert!(stopped.is_some());
        assert_eq!(stopped.unwrap().event, AnnounceEvent::Stopped);
    }

    #[test]
    fn parse_http_announce_response_decodes_compact_ipv6_peers6_and_mixed_peers() {
        use std::collections::BTreeMap;

        let v4_peer: SocketAddr = "203.0.113.42:51413".parse().unwrap();
        let v6_peer_a: SocketAddr = "[2001:db8::10]:6881".parse().unwrap();
        let v6_peer_b: SocketAddr = "[2001:db8:cafe::2]:51414".parse().unwrap();

        let mut peers4 = Vec::new();
        if let SocketAddr::V4(v4) = v4_peer {
            peers4.extend_from_slice(&v4.ip().octets());
            peers4.extend_from_slice(&v4.port().to_be_bytes());
        }

        let mut peers6 = Vec::new();
        for addr in [v6_peer_a, v6_peer_b] {
            if let SocketAddr::V6(v6) = addr {
                peers6.extend_from_slice(&v6.ip().octets());
                peers6.extend_from_slice(&v6.port().to_be_bytes());
            }
        }
        // Append an unspecified IPv6 and a zero-port IPv6 that must be filtered out,
        // plus 5 truncated trailing bytes that must not panic.
        peers6.extend_from_slice(&Ipv6Addr::UNSPECIFIED.octets());
        peers6.extend_from_slice(&6881u16.to_be_bytes());
        peers6.extend_from_slice(&"2001:db8::99".parse::<Ipv6Addr>().unwrap().octets());
        peers6.extend_from_slice(&0u16.to_be_bytes());
        peers6.extend_from_slice(&[0xaa, 0xbb, 0xcc, 0xdd, 0xee]);

        let mut dict = BTreeMap::new();
        dict.insert(b"interval".to_vec(), BencodeValue::Int(900));
        dict.insert(b"min interval".to_vec(), BencodeValue::Int(60));
        dict.insert(b"complete".to_vec(), BencodeValue::Int(12));
        dict.insert(b"incomplete".to_vec(), BencodeValue::Int(4));
        dict.insert(b"peers".to_vec(), BencodeValue::Bytes(peers4));
        dict.insert(b"peers6".to_vec(), BencodeValue::Bytes(peers6));

        let raw = BencodeValue::Dict(dict).encode();
        let resp = parse_http_announce_response(&raw).unwrap();
        assert_eq!(resp.interval, 900);
        assert_eq!(resp.min_interval, Some(60));
        assert_eq!(resp.complete, Some(12));
        assert_eq!(resp.incomplete, Some(4));
        assert_eq!(resp.peers, vec![v4_peer, v6_peer_a, v6_peer_b]);
    }

    #[test]
    fn parse_compact_peers6_handles_short_and_truncated_buffers_without_panic() {
        assert!(parse_compact_peers_v6(&[]).is_empty());
        assert!(parse_compact_peers_v6(&[1, 2, 3, 4, 5]).is_empty());
        assert!(parse_compact_peers_v6(&[0x20; 17]).is_empty());

        let mut one_plus_tail = Vec::new();
        let expected: SocketAddr = "[2606:4700:4700::1111]:443".parse().unwrap();
        if let SocketAddr::V6(v6) = expected {
            one_plus_tail.extend_from_slice(&v6.ip().octets());
            one_plus_tail.extend_from_slice(&v6.port().to_be_bytes());
        }
        one_plus_tail.extend_from_slice(&[0xff; 17]);
        assert_eq!(parse_compact_peers_v6(&one_plus_tail), vec![expected]);
    }

    #[test]
    fn udp_bind_addr_matches_target_ip_family() {
        let v4: SocketAddr = "198.51.100.1:6969".parse().unwrap();
        let v6: SocketAddr = "[2001:db8::1]:6969".parse().unwrap();
        assert_eq!(udp_bind_addr_for_target(v4), "0.0.0.0:0");
        assert_eq!(udp_bind_addr_for_target(v6), "[::]:0");
    }

    #[tokio::test]
    async fn read_http_body_capped_enforces_streaming_size_limit() {
        use axum::{routing::get, Router};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let app = Router::new()
            .route("/small", get(|| async { vec![b'a'; 128] }))
            .route("/big", get(|| async { vec![b'x'; 1024] }));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let chunked_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let chunked_addr = chunked_listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = chunked_listener.accept().await {
                let mut req_buf = [0u8; 1024];
                let _ = sock.read(&mut req_buf).await;
                let _ = sock
                    .write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n")
                    .await;
                let chunk = vec![b'z'; 512];
                let _ = sock.write_all(b"200\r\n").await;
                let _ = sock.write_all(&chunk).await;
                let _ = sock.write_all(b"\r\n0\r\n\r\n").await;
            }
        });

        let client = Client::builder().no_proxy().build().unwrap();
        let ok_resp = client
            .get(format!("http://{addr}/small"))
            .send()
            .await
            .unwrap();
        let ok_bytes = read_http_body_capped(ok_resp, 256).await.unwrap();
        assert_eq!(ok_bytes.len(), 128);

        let big_resp = client
            .get(format!("http://{addr}/big"))
            .send()
            .await
            .unwrap();
        let err = read_http_body_capped(big_resp, 256).await.unwrap_err();
        assert!(err.to_string().contains("exceeds 256 bytes limit"));

        let streamed_resp = client
            .get(format!("http://{chunked_addr}/streamed"))
            .send()
            .await
            .unwrap();
        let err_streamed = read_http_body_capped(streamed_resp, 256)
            .await
            .unwrap_err();
        assert!(err_streamed.to_string().contains("exceeds 256 bytes limit"));
    }

    #[test]
    fn stopped_announce_failure_preserves_stats_and_retains_retry_state() {
        let mut session = TrackerSession::new(false);
        session.session_started = true;
        session.record_uploaded(4096);
        session.record_downloaded(8192);
        let now = Instant::now();

        let stopped = session
            .plan_announce(AnnounceEvent::Stopped, 0, true, now, true)
            .unwrap();
        assert_eq!(stopped.uploaded, 4096);
        assert_eq!(stopped.downloaded, 8192);

        session.commit_announce_failure(
            "https://tracker.example/announce",
            &stopped,
            "connection reset",
            12,
            now,
        );

        assert!(session.pending_stopped);
        assert_eq!(session.session_uploaded, 4096);
        assert_eq!(session.session_downloaded, 8192);

        let retry_at = now + Duration::from_secs(31);
        assert_eq!(session.next_due_event(retry_at), Some(AnnounceEvent::Stopped));
        let retry_plan = session
            .plan_announce(AnnounceEvent::Stopped, 0, true, retry_at, true)
            .unwrap();
        assert_eq!(retry_plan.uploaded, 4096);
        assert_eq!(retry_plan.downloaded, 8192);

        let ok_resp = AnnounceResponse {
            interval: 1800,
            min_interval: None,
            complete: Some(1),
            incomplete: Some(0),
            peers: Vec::new(),
            warning_message: None,
        };
        session.commit_announce_success(
            "https://tracker.example/announce",
            &retry_plan,
            &ok_resp,
            8,
            retry_at,
        );
        assert!(!session.pending_stopped);
        assert_eq!(session.session_uploaded, 0);
        assert_eq!(session.session_downloaded, 0);
        assert_eq!(session.next_due_event(retry_at + Duration::from_secs(5)), None);
    }

    #[tokio::test]
    async fn announce_udp_parses_bep15_action3_error_and_retransmits_on_drop() {
        // 1) Action 3 error packet surfaced cleanly on announce.
        let err_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let err_addr = err_sock.local_addr().unwrap();
        tokio::spawn(async move {
            let mut buf = [0u8; 256];
            if let Ok((n, peer)) = err_sock.recv_from(&mut buf).await {
                if n >= 16 {
                    let tx = &buf[12..16];
                    let mut conn = [0u8; 16];
                    conn[0..4].copy_from_slice(&0u32.to_be_bytes());
                    conn[4..8].copy_from_slice(tx);
                    conn[8..16].copy_from_slice(&0x1122334455667788u64.to_be_bytes());
                    let _ = err_sock.send_to(&conn, peer).await;
                }
            }
            if let Ok((n, peer)) = err_sock.recv_from(&mut buf).await {
                if n >= 16 {
                    let tx = &buf[12..16];
                    let msg = b"torrent not registered";
                    let mut pkt = Vec::with_capacity(8 + msg.len());
                    pkt.extend_from_slice(&3u32.to_be_bytes());
                    pkt.extend_from_slice(tx);
                    pkt.extend_from_slice(msg);
                    let _ = err_sock.send_to(&pkt, peer).await;
                }
            }
        });

        let params_err = AnnounceParams {
            announce_url: format!("udp://{err_addr}/announce"),
            info_hash: [1u8; 20],
            peer_id: [2u8; 20],
            port: 51413,
            uploaded: 0,
            downloaded: 0,
            left: 100,
            event: AnnounceEvent::Started,
            numwant: 50,
            key: Some("AABBCCDD".into()),
        };
        let err = announce_udp(&params_err, Duration::from_secs(2), false, None, None)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("torrent not registered"),
            "unexpected udp error: {err}"
        );

        // 2) Drops first connect packet, succeeds on bounded retransmit.
        let retry_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let retry_addr = retry_sock.local_addr().unwrap();
        tokio::spawn(async move {
            let mut buf = [0u8; 256];
            // Drop first connect packet
            let _ = retry_sock.recv_from(&mut buf).await;
            // Reply to retransmitted connect packet
            if let Ok((n, peer)) = retry_sock.recv_from(&mut buf).await {
                if n >= 16 {
                    let tx = &buf[12..16];
                    let mut conn = [0u8; 16];
                    conn[0..4].copy_from_slice(&0u32.to_be_bytes());
                    conn[4..8].copy_from_slice(tx);
                    conn[8..16].copy_from_slice(&0x99u64.to_be_bytes());
                    let _ = retry_sock.send_to(&conn, peer).await;
                }
            }
            // Reply to announce packet
            if let Ok((n, peer)) = retry_sock.recv_from(&mut buf).await {
                if n >= 16 {
                    let tx = &buf[12..16];
                    let mut ann = vec![0u8; 26];
                    ann[0..4].copy_from_slice(&1u32.to_be_bytes());
                    ann[4..8].copy_from_slice(tx);
                    ann[8..12].copy_from_slice(&900u32.to_be_bytes());
                    ann[12..16].copy_from_slice(&2u32.to_be_bytes());
                    ann[16..20].copy_from_slice(&5u32.to_be_bytes());
                    ann[20..24].copy_from_slice(&[203, 0, 113, 9]);
                    ann[24..26].copy_from_slice(&6881u16.to_be_bytes());
                    let _ = retry_sock.send_to(&ann, peer).await;
                }
            }
        });

        let params_ok = AnnounceParams {
            announce_url: format!("udp://{retry_addr}/announce"),
            info_hash: [3u8; 20],
            peer_id: [4u8; 20],
            port: 51413,
            uploaded: 0,
            downloaded: 0,
            left: 100,
            event: AnnounceEvent::Started,
            numwant: 50,
            key: Some("11223344".into()),
        };
        let ok = announce_udp(&params_ok, Duration::from_millis(900), false, None, None)
            .await
            .unwrap();
        assert_eq!(ok.interval, 900);
        assert_eq!(ok.complete, Some(5));
        assert_eq!(ok.incomplete, Some(2));
        assert_eq!(ok.peers, vec!["203.0.113.9:6881".parse().unwrap()]);
    }
}
