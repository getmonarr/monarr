use crate::bencode::{decode, BencodeValue};
use monarr_core::{MonarrError, Result};
use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

pub const OUR_UT_PEX_ID: u8 = 1;
pub const MAX_PEX_PEERS_PER_MSG: usize = 50;

#[derive(Debug, Clone, Default)]
pub struct ExtHandshake {
    pub ut_pex_id: Option<u8>,
    pub reqq: Option<u32>,
    pub client: Option<String>,
}

pub fn encode_ext_handshake(pex_enabled: bool, reqq: u32) -> Vec<u8> {
    let mut m = BTreeMap::new();
    if pex_enabled {
        m.insert(
            b"ut_pex".to_vec(),
            BencodeValue::Int(i64::from(OUR_UT_PEX_ID)),
        );
    }
    let mut root = BTreeMap::new();
    root.insert(b"m".to_vec(), BencodeValue::Dict(m));
    root.insert(b"reqq".to_vec(), BencodeValue::Int(i64::from(reqq)));
    root.insert(b"v".to_vec(), BencodeValue::Bytes(b"Monarr 0.1.0".to_vec()));
    BencodeValue::Dict(root).encode()
}

pub fn parse_ext_handshake(payload: &[u8]) -> Result<ExtHandshake> {
    let val = decode(payload)?;
    let ut_pex_id = val
        .dict_get("m")
        .and_then(|m| m.dict_get("ut_pex"))
        .and_then(BencodeValue::as_int)
        .and_then(|v| u8::try_from(v).ok())
        .filter(|&id| id > 0);
    let reqq = val
        .dict_get("reqq")
        .and_then(BencodeValue::as_int)
        .and_then(|v| u32::try_from(v).ok())
        .filter(|&n| n > 0);
    let client = val
        .dict_get("v")
        .and_then(BencodeValue::as_str)
        .map(ToOwned::to_owned);
    Ok(ExtHandshake {
        ut_pex_id,
        reqq,
        client,
    })
}

pub fn encode_ut_pex(addrs: &[SocketAddr]) -> Vec<u8> {
    let mut added4 = Vec::new();
    let mut flags4 = Vec::new();
    let mut added6 = Vec::new();
    let mut flags6 = Vec::new();

    for addr in addrs.iter().take(MAX_PEX_PEERS_PER_MSG) {
        if addr.port() == 0 {
            continue;
        }
        match addr {
            SocketAddr::V4(v4) => {
                added4.extend_from_slice(&v4.ip().octets());
                added4.extend_from_slice(&v4.port().to_be_bytes());
                flags4.push(0x00);
            }
            SocketAddr::V6(v6) => {
                added6.extend_from_slice(&v6.ip().octets());
                added6.extend_from_slice(&v6.port().to_be_bytes());
                flags6.push(0x00);
            }
        }
    }

    let mut root = BTreeMap::new();
    root.insert(b"added".to_vec(), BencodeValue::Bytes(added4));
    root.insert(b"added.f".to_vec(), BencodeValue::Bytes(flags4));
    if !added6.is_empty() {
        root.insert(b"added6".to_vec(), BencodeValue::Bytes(added6));
        root.insert(b"added6.f".to_vec(), BencodeValue::Bytes(flags6));
    }
    BencodeValue::Dict(root).encode()
}

pub fn parse_ut_pex(payload: &[u8]) -> Result<Vec<SocketAddr>> {
    let val = decode(payload)?;
    if !matches!(val, BencodeValue::Dict(_)) {
        return Err(MonarrError::Parse("ut_pex payload is not a dict".into()));
    }
    let mut peers = Vec::new();
    if let Some(added) = val.dict_get("added").and_then(BencodeValue::as_bytes) {
        for chunk in added.chunks_exact(6) {
            if peers.len() >= MAX_PEX_PEERS_PER_MSG {
                break;
            }
            let ip = Ipv4Addr::new(chunk[0], chunk[1], chunk[2], chunk[3]);
            let port = u16::from_be_bytes([chunk[4], chunk[5]]);
            if port > 0 && !ip.is_unspecified() {
                peers.push(SocketAddr::new(IpAddr::V4(ip), port));
            }
        }
    }
    if let Some(added6) = val.dict_get("added6").and_then(BencodeValue::as_bytes) {
        for chunk in added6.chunks_exact(18) {
            if peers.len() >= MAX_PEX_PEERS_PER_MSG {
                break;
            }
            let mut octets = [0u8; 16];
            octets.copy_from_slice(&chunk[..16]);
            let ip = Ipv6Addr::from(octets);
            let port = u16::from_be_bytes([chunk[16], chunk[17]]);
            if port > 0 && !ip.is_unspecified() {
                peers.push(SocketAddr::new(IpAddr::V6(ip), port));
            }
        }
    }
    Ok(peers)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ext_handshake_and_ut_pex_roundtrip_ipv4_and_ipv6() {
        let hs_raw = encode_ext_handshake(true, 250);
        let parsed = parse_ext_handshake(&hs_raw).unwrap();
        assert_eq!(parsed.ut_pex_id, Some(OUR_UT_PEX_ID));
        assert_eq!(parsed.reqq, Some(250));
        assert_eq!(parsed.client.as_deref(), Some("Monarr 0.1.0"));

        let hs_strict = parse_ext_handshake(&encode_ext_handshake(false, 64)).unwrap();
        assert_eq!(hs_strict.ut_pex_id, None);
        assert_eq!(hs_strict.reqq, Some(64));

        let peers: Vec<SocketAddr> = vec![
            "203.0.113.10:51413".parse().unwrap(),
            "[2001:db8::1]:6881".parse().unwrap(),
        ];
        let pex_raw = encode_ut_pex(&peers);
        let decoded = parse_ut_pex(&pex_raw).unwrap();
        assert_eq!(decoded, peers);
    }
}
