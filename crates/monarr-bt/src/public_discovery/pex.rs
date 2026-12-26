use super::metadata_exchange::OUR_UT_METADATA_ID;
use crate::bencode::{decode, BencodeValue};
use monarr_core::{MonarrError, Result};
use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

pub const OUR_UT_PEX_ID: u8 = 1;
pub const MAX_PEX_PEERS_PER_MSG: usize = 50;
pub const EXT_CLIENT_VERSION: &str = concat!("Monarr ", env!("CARGO_PKG_VERSION"));

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExtHandshake {
    pub ut_pex_id: Option<u8>,
    pub ut_metadata_id: Option<u8>,
    pub metadata_size: Option<u64>,
    pub reqq: Option<u32>,
    pub client: Option<String>,
}

pub fn encode_ext_handshake(pex_enabled: bool, reqq: u32) -> Vec<u8> {
    encode_ext_handshake_with_caps(pex_enabled, false, None, reqq)
}

pub fn encode_ext_handshake_with_caps(
    pex_enabled: bool,
    metadata_enabled: bool,
    metadata_size: Option<u64>,
    reqq: u32,
) -> Vec<u8> {
    let mut m = BTreeMap::new();
    if pex_enabled {
        m.insert(
            b"ut_pex".to_vec(),
            BencodeValue::Int(i64::from(OUR_UT_PEX_ID)),
        );
    }
    if metadata_enabled {
        m.insert(
            b"ut_metadata".to_vec(),
            BencodeValue::Int(i64::from(OUR_UT_METADATA_ID)),
        );
    }
    let mut root = BTreeMap::new();
    root.insert(b"m".to_vec(), BencodeValue::Dict(m));
    if let Some(size) = metadata_size.and_then(|s| i64::try_from(s).ok()) {
        root.insert(b"metadata_size".to_vec(), BencodeValue::Int(size));
    }
    root.insert(b"reqq".to_vec(), BencodeValue::Int(i64::from(reqq)));
    root.insert(
        b"v".to_vec(),
        BencodeValue::Bytes(EXT_CLIENT_VERSION.as_bytes().to_vec()),
    );
    BencodeValue::Dict(root).encode()
}

pub fn parse_ext_handshake(payload: &[u8]) -> Result<ExtHandshake> {
    let val = decode(payload)?;
    let m = val.dict_get("m");
    let ut_pex_id = m
        .and_then(|d| d.dict_get("ut_pex"))
        .and_then(BencodeValue::as_int)
        .and_then(|v| u8::try_from(v).ok())
        .filter(|&id| id > 0);
    let ut_metadata_id = m
        .and_then(|d| d.dict_get("ut_metadata"))
        .and_then(BencodeValue::as_int)
        .and_then(|v| u8::try_from(v).ok())
        .filter(|&id| id > 0);
    let metadata_size = val
        .dict_get("metadata_size")
        .and_then(BencodeValue::as_int)
        .and_then(|v| u64::try_from(v).ok())
        .filter(|&n| n > 0);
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
        ut_metadata_id,
        metadata_size,
        reqq,
        client,
    })
}

/// Encode IPv4 peers + per-peer flags into BEP-11 compact `(added, added.f)` buffers
/// (6 bytes per peer + 1 flag byte per peer).
pub fn encode_compact_peers_v4(peers: &[(SocketAddr, u8)]) -> (Vec<u8>, Vec<u8>) {
    let mut added = Vec::new();
    let mut flags = Vec::new();
    for &(addr, flag) in peers {
        if addr.port() == 0 || addr.ip().is_unspecified() {
            continue;
        }
        if let SocketAddr::V4(v4) = addr {
            added.extend_from_slice(&v4.ip().octets());
            added.extend_from_slice(&v4.port().to_be_bytes());
            flags.push(flag);
        }
    }
    (added, flags)
}

/// Encode IPv6 peers + per-peer flags into BEP-11 compact `(added6, added6.f)` buffers
/// (18 bytes per peer: 16-byte big-endian IPv6 + 2-byte port, plus 1 flag byte per peer).
pub fn encode_compact_peers_v6(peers: &[(SocketAddr, u8)]) -> (Vec<u8>, Vec<u8>) {
    let mut added6 = Vec::new();
    let mut flags6 = Vec::new();
    for &(addr, flag) in peers {
        if addr.port() == 0 || addr.ip().is_unspecified() {
            continue;
        }
        if let SocketAddr::V6(v6) = addr {
            added6.extend_from_slice(&v6.ip().octets());
            added6.extend_from_slice(&v6.port().to_be_bytes());
            flags6.push(flag);
        }
    }
    (added6, flags6)
}

/// Decode BEP-11 compact IPv4 `(added, added.f)` buffers without panicking on truncated inputs.
pub fn decode_compact_peers_v4(added: &[u8], flags: &[u8]) -> Vec<(SocketAddr, u8)> {
    let mut out = Vec::with_capacity((added.len() / 6).min(MAX_PEX_PEERS_PER_MSG));
    for (idx, chunk) in added.chunks_exact(6).enumerate() {
        if out.len() >= MAX_PEX_PEERS_PER_MSG {
            break;
        }
        let ip = Ipv4Addr::new(chunk[0], chunk[1], chunk[2], chunk[3]);
        let port = u16::from_be_bytes([chunk[4], chunk[5]]);
        if port > 0 && !ip.is_unspecified() {
            let flag = flags.get(idx).copied().unwrap_or(0);
            out.push((SocketAddr::new(IpAddr::V4(ip), port), flag));
        }
    }
    out
}

/// Decode BEP-11 compact IPv6 `(added6, added6.f)` buffers without panicking on truncated inputs.
pub fn decode_compact_peers_v6(added6: &[u8], flags6: &[u8]) -> Vec<(SocketAddr, u8)> {
    let mut out = Vec::with_capacity((added6.len() / 18).min(MAX_PEX_PEERS_PER_MSG));
    for (idx, chunk) in added6.chunks_exact(18).enumerate() {
        if out.len() >= MAX_PEX_PEERS_PER_MSG {
            break;
        }
        let mut octets = [0u8; 16];
        octets.copy_from_slice(&chunk[..16]);
        let ip = Ipv6Addr::from(octets);
        let port = u16::from_be_bytes([chunk[16], chunk[17]]);
        if port > 0 && !ip.is_unspecified() {
            let flag = flags6.get(idx).copied().unwrap_or(0);
            out.push((SocketAddr::new(IpAddr::V6(ip), port), flag));
        }
    }
    out
}

pub fn encode_ut_pex(addrs: &[SocketAddr]) -> Vec<u8> {
    let with_flags: Vec<(SocketAddr, u8)> = addrs.iter().copied().map(|a| (a, 0x00)).collect();
    encode_ut_pex_with_flags(&with_flags)
}

pub fn encode_ut_pex_with_flags(peers: &[(SocketAddr, u8)]) -> Vec<u8> {
    let bounded: Vec<(SocketAddr, u8)> = peers
        .iter()
        .copied()
        .filter(|(addr, _)| addr.port() > 0 && !addr.ip().is_unspecified())
        .take(MAX_PEX_PEERS_PER_MSG)
        .collect();

    let (added4, flags4) = encode_compact_peers_v4(&bounded);
    let (added6, flags6) = encode_compact_peers_v6(&bounded);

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
    Ok(parse_ut_pex_with_flags(payload)?
        .into_iter()
        .map(|(addr, _)| addr)
        .collect())
}

pub fn parse_ut_pex_with_flags(payload: &[u8]) -> Result<Vec<(SocketAddr, u8)>> {
    let val = decode(payload)?;
    if !matches!(val, BencodeValue::Dict(_)) {
        return Err(MonarrError::Parse("ut_pex payload is not a dict".into()));
    }
    let mut peers = Vec::new();
    if let Some(added) = val.dict_get("added").and_then(BencodeValue::as_bytes) {
        let flags4 = val
            .dict_get("added.f")
            .and_then(BencodeValue::as_bytes)
            .unwrap_or(&[]);
        for entry in decode_compact_peers_v4(added, flags4) {
            if peers.len() >= MAX_PEX_PEERS_PER_MSG {
                break;
            }
            peers.push(entry);
        }
    }
    if let Some(added6) = val.dict_get("added6").and_then(BencodeValue::as_bytes) {
        let flags6 = val
            .dict_get("added6.f")
            .and_then(BencodeValue::as_bytes)
            .unwrap_or(&[]);
        for entry in decode_compact_peers_v6(added6, flags6) {
            if peers.len() >= MAX_PEX_PEERS_PER_MSG {
                break;
            }
            peers.push(entry);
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
        assert_eq!(parsed.ut_metadata_id, None);
        assert_eq!(parsed.metadata_size, None);
        assert_eq!(parsed.reqq, Some(250));
        assert_eq!(parsed.client.as_deref(), Some(EXT_CLIENT_VERSION));

        let hs_meta_raw = encode_ext_handshake_with_caps(true, true, Some(65536), 128);
        let hs_meta = parse_ext_handshake(&hs_meta_raw).unwrap();
        assert_eq!(hs_meta.ut_pex_id, Some(OUR_UT_PEX_ID));
        assert_eq!(hs_meta.ut_metadata_id, Some(OUR_UT_METADATA_ID));
        assert_eq!(hs_meta.metadata_size, Some(65536));
        assert_eq!(hs_meta.reqq, Some(128));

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

    #[test]
    fn added6_compact_encode_decode_with_flags_and_truncation_safety() {
        let peers_with_flags: Vec<(SocketAddr, u8)> = vec![
            ("198.51.100.7:51413".parse().unwrap(), 0x01),
            ("[2001:db8::1]:6881".parse().unwrap(), 0x02),
            ("[2001:db8:1::9]:51415".parse().unwrap(), 0x03),
        ];

        let (added6, flags6) = encode_compact_peers_v6(&peers_with_flags);
        assert_eq!(added6.len(), 36);
        assert_eq!(flags6, vec![0x02, 0x03]);
        assert_eq!(
            decode_compact_peers_v6(&added6, &flags6),
            vec![peers_with_flags[1], peers_with_flags[2]]
        );

        let wire = encode_ut_pex_with_flags(&peers_with_flags);
        let decoded = parse_ut_pex_with_flags(&wire).unwrap();
        assert_eq!(decoded, peers_with_flags);

        // Truncated added6 + short flags6 must not panic.
        let mut truncated = added6;
        truncated.extend_from_slice(&[0xaa; 7]);
        let decoded_trunc = decode_compact_peers_v6(&truncated, &[0x09]);
        assert_eq!(
            decoded_trunc,
            vec![
                ("[2001:db8::1]:6881".parse().unwrap(), 0x09),
                ("[2001:db8:1::9]:51415".parse().unwrap(), 0x00),
            ]
        );
    }
}
