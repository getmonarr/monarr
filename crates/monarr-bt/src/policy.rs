use crate::metainfo::TorrentMetainfo;
use monarr_core::config::BtNativeConfig;
use monarr_core::{MonarrError, Result};
use rand::Rng;
use serde::{Deserialize, Serialize};

/// Forbidden third-party client prefixes to enforce honest client reporting
/// (spoofing foreign clients is a permaban offense on private trackers).
const FORBIDDEN_SPOOF_PREFIXES: &[&str] = &[
    "-qB", "-UT", "-TR", "-DE", "-LT", "-AZ", "-RT", "-BT", "-lt",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwarmPolicy {
    pub is_private: bool,
    pub dht_enabled: bool,
    pub pex_enabled: bool,
    pub lsd_enabled: bool,
    pub allow_fallback_trackers: bool,
}

impl SwarmPolicy {
    /// Derive swarm capabilities honoring BEP-27 (`private=1`).
    /// Under the safe default (`allow_private_override = false`), private torrents
    /// strictly force DHT, PEX, LSD, and fallback trackers OFF.
    pub fn derive(meta: &TorrentMetainfo, cfg: &BtNativeConfig) -> Self {
        if meta.is_private && !cfg.allow_private_override {
            Self {
                is_private: true,
                dht_enabled: false,
                pex_enabled: false,
                lsd_enabled: false,
                allow_fallback_trackers: false,
            }
        } else {
            Self {
                is_private: meta.is_private,
                dht_enabled: cfg.enable_dht_public,
                pex_enabled: cfg.enable_pex_public,
                lsd_enabled: cfg.enable_lsd_public,
                allow_fallback_trackers: !meta.is_private,
            }
        }
    }
}

/// Generate a valid 20-byte honest Monarr Peer-ID, rejecting known spoofed client prefixes.
pub fn generate_honest_peer_id(prefix: &str) -> Result<[u8; 20]> {
    for bad in FORBIDDEN_SPOOF_PREFIXES {
        if prefix.starts_with(bad) {
            return Err(MonarrError::Policy(format!(
                "refusing spoofed BitTorrent Peer-ID prefix '{prefix}'; use an honest Monarr prefix (e.g. '-MN0100-')"
            )));
        }
    }
    let prefix_bytes = prefix.as_bytes();
    if prefix_bytes.len() > 12 {
        return Err(MonarrError::Config(
            "peer_id_prefix must be at most 12 bytes".into(),
        ));
    }
    let mut id = [0u8; 20];
    id[..prefix_bytes.len()].copy_from_slice(prefix_bytes);
    let mut rng = rand::thread_rng();
    const ALPHABET: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
    for slot in &mut id[prefix_bytes.len()..] {
        let idx = rng.gen_range(0..ALPHABET.len());
        *slot = ALPHABET[idx];
    }
    Ok(id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bencode::BencodeValue;
    use sha1::{Digest, Sha1};
    use std::collections::BTreeMap;

    fn sample_torrent(private_flag: i64) -> TorrentMetainfo {
        let mut info = BTreeMap::new();
        info.insert(
            b"name".to_vec(),
            BencodeValue::Bytes(b"sample.bin".to_vec()),
        );
        info.insert(b"length".to_vec(), BencodeValue::Int(16));
        info.insert(b"piece length".to_vec(), BencodeValue::Int(16384));
        info.insert(
            b"pieces".to_vec(),
            BencodeValue::Bytes(Sha1::digest(b"0123456789abcdef").to_vec()),
        );
        info.insert(b"private".to_vec(), BencodeValue::Int(private_flag));

        let mut root = BTreeMap::new();
        root.insert(
            b"announce".to_vec(),
            BencodeValue::Bytes(b"https://private.tracker/announce".to_vec()),
        );
        root.insert(b"info".to_vec(), BencodeValue::Dict(info));
        TorrentMetainfo::from_bytes(&BencodeValue::Dict(root).encode()).unwrap()
    }

    #[test]
    fn bep27_private_torrent_hard_disables_dht_pex_lsd() {
        let meta = sample_torrent(1);
        let cfg = BtNativeConfig {
            enable_dht_public: true,
            enable_pex_public: true,
            enable_lsd_public: true,
            allow_private_override: false,
            ..Default::default()
        };
        let policy = SwarmPolicy::derive(&meta, &cfg);
        assert!(policy.is_private);
        assert!(!policy.dht_enabled);
        assert!(!policy.pex_enabled);
        assert!(!policy.lsd_enabled);
        assert!(!policy.allow_fallback_trackers);
    }

    #[test]
    fn rejects_spoofed_client_peer_id_prefixes() {
        assert!(generate_honest_peer_id("-qB4650-").is_err());
        assert!(generate_honest_peer_id("-TR4000-").is_err());
        let id = generate_honest_peer_id("-MN0100-").unwrap();
        assert!(id.starts_with(b"-MN0100-"));
    }
}
