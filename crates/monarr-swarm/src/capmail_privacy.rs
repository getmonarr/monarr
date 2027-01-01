//! Only CAPMail delivery uses the address book. Swarm envelopes, the
//! peer directory and operator diagnostics have no need for a mailbox.
use super::*;
use std::collections::BTreeMap;
use std::fmt;

// Existing messages can still be verified during an upgrade. We never
// sign V1 or accept it under a V2 prefix.
pub(super) const LEGACY_DOMAIN: &str = "monarr.swarm.capmail.v1";
pub(super) const LEGACY_PREFIX: &str = "MYCELIUM_CAPMAIL_V1:";

impl fmt::Debug for SwarmCapmailConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SwarmCapmailConfig")
            .field("peer_count", &self.peers.len())
            .field("poll_secs", &self.poll_secs)
            .finish_non_exhaustive()
    }
}

impl fmt::Debug for SwarmCapmailMessage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SwarmCapmailMessage")
            .field("kind", &self.kind_label())
            .finish_non_exhaustive()
    }
}

impl CapmailStatusSnapshot {
    pub(crate) fn public_status(&self) -> Value {
        let timestamp = |s: &Option<String>| {
            s.as_deref()
                .and_then(|v| chrono::DateTime::parse_from_rfc3339(v).ok())
                .map(|v| v.to_rfc3339())
        };
        json!({
            "capmail_connected": self.capmail_connected,
            "capmail_peer_count": self.capmail_peer_count,
            "capmail_last_poll_at": timestamp(&self.capmail_last_poll_at),
            "capmail_last_beacon_at": timestamp(&self.capmail_last_beacon_at),
            "capmail_has_error": self.capmail_last_error.is_some(),
        })
    }
}

impl Serialize for CapmailStatusSnapshot {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        self.public_status().serialize(s)
    }
}

impl fmt::Debug for CapmailStatusSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.public_status(), f)
    }
}

// Bind the local challenge to the intended destination and exact send time.
// This does not identify the member or change any certificate commitments.
pub(super) fn ping_guard(address: &str, id: &str, at: i64) -> String {
    blake3::hash(format!("mycelium.ping.v2/{id}/{at}/{address}").as_bytes())
        .to_hex()
        .to_string()
}

// A manifest can contain escaped JSON strings. Decode those before screening
// text. Binary piece hashes in a torrent can legitimately contain a lone '@'.
pub(super) fn mailbox_in(bytes: &[u8]) -> bool {
    fn literal(bytes: &[u8]) -> bool {
        bytes.iter().enumerate().any(|(i, &c)| {
            if c != b'@' || i == 0 || bytes[i - 1].is_ascii_whitespace() {
                return false;
            }
            // A mailbox cannot exceed 254 bytes. Stop at control or binary
            // data so unrelated bytes in torrent piece hashes stay valid.
            let tail = &bytes[i + 1..];
            let tail = &tail[..tail.len().min(254)];
            let text = match std::str::from_utf8(tail) {
                Ok(t) => t,
                Err(e) => std::str::from_utf8(&tail[..e.valid_up_to()]).unwrap_or_default(),
            };
            let domain = text
                .split(|c: char| !c.is_alphanumeric() && !matches!(c, '-' | '.' | '_'))
                .next()
                .unwrap_or_default();
            domain
                .split_once('.')
                .is_some_and(|(first, rest)| !first.is_empty() && !rest.is_empty())
        })
    }
    literal(bytes)
        || (bytes.contains(&b'%')
            && url::form_urlencoded::parse(bytes)
                .any(|(name, value)| literal(name.as_bytes()) || literal(value.as_bytes())))
}

impl SwarmCapmailMessage {
    pub(super) fn check_wire_fields(&self, domain: &str) -> Result<()> {
        let invalid = || policy("unsupported or unsafe CAPMail control message");
        let legacy = match domain {
            DOMAIN_SWARM_CAPMAIL => false,
            LEGACY_DOMAIN => true,
            _ => return Err(invalid()),
        };
        let nonce = self.nonce();
        if nonce.is_empty()
            || nonce.len() > 128
            || !nonce
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
        {
            return Err(invalid());
        }
        let route = match self {
            Self::PeerBeacon {
                capmail_address,
                member_id,
                p2p_addr,
                cert,
                ..
            } => {
                // All certificate text is encoded. Even a surplus witness
                // signature ignored by quorum checks must be safe to relay.
                if member_id.contains('@')
                    || cert.member_ed25519_pubkey_b64.contains('@')
                    || cert.capmail_commitment.contains('@')
                    || cert
                        .witness_sigs
                        .iter()
                        .any(|s| s.signature_b64.contains('@'))
                    || p2p_addr
                        .as_ref()
                        .is_some_and(|a| valid_p2p_addr(a).is_none())
                {
                    return Err(invalid());
                }
                capmail_address
            }
            Self::DirectPing {
                ping_id,
                from_member_id,
                from_address,
                ..
            }
            | Self::DirectPong {
                ping_id,
                from_member_id,
                from_address,
                ..
            } => {
                // Echo only a canonical request identifier, never arbitrary text.
                if from_member_id.contains('@')
                    || !Uuid::parse_str(ping_id).is_ok_and(|id| id.to_string() == *ping_id)
                {
                    return Err(invalid());
                }
                from_address
            }
            Self::CatalogAnnounce {
                manifest_json,
                torrent_bytes_b64,
                ..
            } => {
                let parsed: Value = serde_json::from_str(manifest_json).map_err(|_| invalid())?;
                if mailbox_in(manifest_json.as_bytes()) || mailbox_in(parsed.to_string().as_bytes())
                {
                    return Err(invalid());
                }
                if let Some(encoded) = torrent_bytes_b64 {
                    let raw = B64URL.decode(encoded).map_err(|_| invalid())?;
                    if raw.len() > MAX_ANNOUNCED_TORRENT_BYTES || mailbox_in(&raw) {
                        return Err(invalid());
                    }
                }
                return Ok(());
            }
        };
        if (legacy && !valid_email_address(route)) || (!legacy && !route.is_empty()) {
            return Err(invalid());
        }
        Ok(())
    }
}

// Only the aggregate counts cross the control API.
pub(crate) struct RoutePlan {
    targets: Vec<String>,
    pub(crate) unconfigured_certificates: usize,
    pub(crate) withheld_routes: usize,
}

impl SwarmCapmailBridge {
    pub(crate) fn wire_version(&self) -> u8 {
        2
    }

    pub(super) fn resolve_route(&self, commitment: &str, supplied: Option<&str>) -> Result<String> {
        // Keep the encoding of already issued certificates. A different
        // commitment format requires coordinated certificate reissuance.
        let route = self
            .cfg
            .peers
            .iter()
            .find(|addr| {
                blake3::hash(addr.as_bytes())
                    .to_hex()
                    .as_str()
                    .eq_ignore_ascii_case(commitment)
            })
            .ok_or_else(|| policy("CAPMail route not approved"))?;
        if supplied.is_some_and(|v| !v.is_empty() && !v.trim().eq_ignore_ascii_case(route)) {
            return Err(policy("CAPMail route does not match enrolled peer"));
        }
        Ok(route.clone())
    }

    // Explicit configuration permits initial introductions. Once a remote
    // certificate is known, stop sending to an expired or revoked peer.
    pub(crate) async fn route_plan(&self) -> Result<RoutePlan> {
        let contacts: BTreeMap<_, _> = self
            .cfg
            .peers
            .iter()
            .map(|addr| (blake3::hash(addr.as_bytes()).to_hex().to_string(), addr))
            .collect();
        let mut current = BTreeMap::new();
        let mut unconfigured_certificates = 0;
        let known = self
            .swarm_db
            .call_conn(|conn| {
                let mut stmt = conn
                    .prepare("SELECT member_id, cert_json FROM swarm_member_keys")
                    .map_err(db_err)?;
                let rows = stmt
                    .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                    .map_err(db_err)?;
                rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db_err)
            })
            .await?;
        let now = Utc::now();
        for (member, raw) in known {
            let cert: SwarmMemberCert = serde_json::from_str(&raw)
                .map_err(|_| policy("invalid stored peer certificate"))?;
            let Some(&dest) = contacts.get(&cert.capmail_commitment.to_ascii_lowercase()) else {
                unconfigured_certificates += 1;
                continue;
            };
            let count = current.entry(dest).or_insert(0usize);
            match self.trusted_sender(&member, Some(dest), now).await {
                Ok(_) => *count += 1,
                Err(MonarrError::Policy(_) | MonarrError::NotFound(_)) => (),
                Err(e) => return Err(e),
            }
        }
        // Superseded certificates may stay in the directory. Never let
        // row order decide between two active identities for one route.
        let targets: Vec<_> = self
            .cfg
            .peers
            .iter()
            .filter(|dest| matches!(current.get(*dest), None | Some(1)))
            .cloned()
            .collect();
        Ok(RoutePlan {
            unconfigured_certificates,
            withheld_routes: self.cfg.peers.len() - targets.len(),
            targets,
        })
    }

    pub(super) async fn known_peer_addresses(&self) -> Result<Vec<String>> {
        Ok(self.route_plan().await?.targets)
    }

    pub(crate) async fn ping_targets(&self, explicit: Option<&str>) -> Result<Vec<String>> {
        let mut targets = self.known_peer_addresses().await?;
        if let Some(dest) = explicit {
            targets.retain(|t| t.eq_ignore_ascii_case(dest.trim()));
            if targets.is_empty() {
                return Err(policy("CAPMail route not approved"));
            }
        }
        Ok(targets)
    }
}
