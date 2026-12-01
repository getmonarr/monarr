use crate::bencode::{decode, BencodeValue};
use monarr_core::{redact_url_secrets, MonarrError, Result};
use percent_encoding::{percent_encode, NON_ALPHANUMERIC};
use rand::Rng;
use reqwest::Client;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;
use tokio::net::UdpSocket;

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
    if params.announce_url.starts_with("udp://") {
        announce_udp(params, timeout).await
    } else if params.announce_url.starts_with("http://")
        || params.announce_url.starts_with("https://")
    {
        announce_http(http, params, timeout).await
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

async fn announce_http(
    http: &Client,
    params: &AnnounceParams,
    timeout: Duration,
) -> Result<AnnounceResponse> {
    let encoded_hash = percent_encode(&params.info_hash, NON_ALPHANUMERIC).to_string();
    let encoded_peer = percent_encode(&params.peer_id, NON_ALPHANUMERIC).to_string();

    let sep = if params.announce_url.contains('?') {
        "&"
    } else {
        "?"
    };
    let mut url = format!(
        "{}{sep}info_hash={encoded_hash}&peer_id={encoded_peer}&port={}&uploaded={}&downloaded={}&left={}&compact=1&numwant={}",
        params.announce_url, params.port, params.uploaded, params.downloaded, params.left, params.numwant
    );
    if let Some(ev) = params.event.as_str() {
        url.push_str("&event=");
        url.push_str(ev);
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

    let raw = resp.bytes().await.map_err(|e| MonarrError::Transfer {
        backend: "native_bt".into(),
        message: e.to_string(),
    })?;
    parse_http_announce_response(&raw)
}

pub fn parse_http_announce_response(raw: &[u8]) -> Result<AnnounceResponse> {
    let val = decode(raw)?;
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
                for chunk in compact.chunks_exact(6) {
                    let ip = Ipv4Addr::new(chunk[0], chunk[1], chunk[2], chunk[3]);
                    let port = u16::from_be_bytes([chunk[4], chunk[5]]);
                    if port > 0 {
                        peers.push(SocketAddr::new(IpAddr::V4(ip), port));
                    }
                }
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
                            peers.push(SocketAddr::new(ip, port));
                        }
                    }
                }
            }
            _ => {}
        }
    }
    if let Some(compact6) = val.dict_get("peers6").and_then(BencodeValue::as_bytes) {
        for chunk in compact6.chunks_exact(18) {
            let mut octets = [0u8; 16];
            octets.copy_from_slice(&chunk[..16]);
            let ip = Ipv6Addr::from(octets);
            let port = u16::from_be_bytes([chunk[16], chunk[17]]);
            if port > 0 {
                peers.push(SocketAddr::new(IpAddr::V6(ip), port));
            }
        }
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

/// BEP-15 UDP tracker announce (connect -> announce).
async fn announce_udp(params: &AnnounceParams, timeout: Duration) -> Result<AnnounceResponse> {
    let parsed = url::Url::parse(&params.announce_url).map_err(|e| MonarrError::Transfer {
        backend: "native_bt".into(),
        message: format!("invalid udp tracker url: {e}"),
    })?;
    let host = parsed.host_str().ok_or_else(|| MonarrError::Transfer {
        backend: "native_bt".into(),
        message: "udp tracker missing host".into(),
    })?;
    let port = parsed.port().unwrap_or(80);
    let sock = UdpSocket::bind("0.0.0.0:0").await?;
    sock.connect((host, port)).await?;

    let tx_id: u32 = rand::thread_rng().gen();
    let mut connect_req = [0u8; 16];
    connect_req[0..8].copy_from_slice(&0x417_2710_1980u64.to_be_bytes());
    connect_req[8..12].copy_from_slice(&0u32.to_be_bytes()); // action = connect
    connect_req[12..16].copy_from_slice(&tx_id.to_be_bytes());
    sock.send(&connect_req).await?;

    let mut resp_buf = [0u8; 2048];
    let n = tokio::time::timeout(timeout, sock.recv(&mut resp_buf))
        .await
        .map_err(|_| MonarrError::Transfer {
            backend: "native_bt".into(),
            message: "udp tracker connect timed out".into(),
        })??;
    if n < 16 {
        return Err(MonarrError::Transfer {
            backend: "native_bt".into(),
            message: "udp connect response too short".into(),
        });
    }
    let resp_action = u32::from_be_bytes(resp_buf[0..4].try_into().unwrap_or([0; 4]));
    let resp_tx = u32::from_be_bytes(resp_buf[4..8].try_into().unwrap_or([0; 4]));
    if resp_action != 0 || resp_tx != tx_id {
        return Err(MonarrError::Transfer {
            backend: "native_bt".into(),
            message: "udp connect action/tx mismatch".into(),
        });
    }
    let conn_id = u64::from_be_bytes(resp_buf[8..16].try_into().unwrap_or([0; 8]));

    let tx_id2: u32 = rand::thread_rng().gen();
    let key: u32 = rand::thread_rng().gen();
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
    sock.send(&ann_req).await?;

    let n2 = tokio::time::timeout(timeout, sock.recv(&mut resp_buf))
        .await
        .map_err(|_| MonarrError::Transfer {
            backend: "native_bt".into(),
            message: "udp tracker announce timed out".into(),
        })??;
    if n2 < 20 {
        return Err(MonarrError::Transfer {
            backend: "native_bt".into(),
            message: "udp announce response too short".into(),
        });
    }
    let a2 = u32::from_be_bytes(resp_buf[0..4].try_into().unwrap_or([0; 4]));
    let tx2 = u32::from_be_bytes(resp_buf[4..8].try_into().unwrap_or([0; 4]));
    if a2 != 1 || tx2 != tx_id2 {
        return Err(MonarrError::Transfer {
            backend: "native_bt".into(),
            message: "udp announce response error".into(),
        });
    }
    let interval = u32::from_be_bytes(resp_buf[8..12].try_into().unwrap_or([0; 4])) as u64;
    let incomplete = u32::from_be_bytes(resp_buf[12..16].try_into().unwrap_or([0; 4]));
    let complete = u32::from_be_bytes(resp_buf[16..20].try_into().unwrap_or([0; 4]));

    let mut peers = Vec::new();
    for chunk in resp_buf[20..n2].chunks_exact(6) {
        let ip = Ipv4Addr::new(chunk[0], chunk[1], chunk[2], chunk[3]);
        let p = u16::from_be_bytes([chunk[4], chunk[5]]);
        if p > 0 {
            peers.push(SocketAddr::new(IpAddr::V4(ip), p));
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
