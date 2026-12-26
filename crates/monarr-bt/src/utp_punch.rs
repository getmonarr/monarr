//! Pure-Rust BEP-55-style authenticated uTP simultaneous hole-punch coordinator.
//!
//! Coordinates signed `0x85 UtpPunchSignal` rendezvous requests strictly inside `SwarmNoise` with:
//! - Ed25519 signature verification and freshness checks,
//! - non-loopback, non-metadata, valid unprivileged port validation via `monarr_core::net`,
//! - per-peer AND per-target-IP rate limiting (prevents UDP amplification/reflection),
//! - bounded pending slot table, token replay rejection, and deterministic timeout cleanup.

use crate::swarm_noise::UtpPunchSignal;
use monarr_core::net::{
    canonicalize_ip, is_ip_blocked, is_link_local_or_metadata_ip, IpScopePolicy,
};
use monarr_core::{MonarrError, Result};
use monarr_swarm_crypto::SwarmSigningKey;
use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};

/// Minimum allowed UDP port for hole-punch rendezvous targets (blocks privileged ports `< 1024`).
pub const MIN_PUNCH_PORT: u16 = 1024;
/// Maximum allowed length for a hole-punch rendezvous token.
pub const MAX_PUNCH_TOKEN_LEN: usize = 128;

/// Policy bounds for [`UtpPunchCoordinator`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UtpPunchConfig {
    pub swarm_id: [u8; 32],
    pub max_pending_slots: usize,
    pub punch_timeout: Duration,
    pub signal_max_age_secs: i64,
    pub max_clock_skew_secs: i64,
    pub max_signals_per_peer_per_window: usize,
    pub max_signals_per_target_ip_per_window: usize,
    pub rate_limit_window: Duration,
    pub ip_scope: IpScopePolicy,
}

impl UtpPunchConfig {
    /// Strict production defaults (`PublicOnly`, bounded slots, per-peer & per-target rate caps).
    pub fn strict(swarm_id: [u8; 32]) -> Self {
        Self {
            swarm_id,
            max_pending_slots: 64,
            punch_timeout: Duration::from_secs(15),
            signal_max_age_secs: 30,
            max_clock_skew_secs: 10,
            max_signals_per_peer_per_window: 4,
            max_signals_per_target_ip_per_window: 6,
            rate_limit_window: Duration::from_secs(60),
            ip_scope: IpScopePolicy::PublicOnly,
        }
    }
}

/// Lifecycle state of a pending uTP simultaneous hole-punch attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PunchSlotState {
    AwaitingPeerSyn,
    RendezvousSent,
    Connected,
    TimedOut,
    Failed,
}

/// Action returned by [`UtpPunchCoordinator::register_inbound_signal`] for the uTP mux to execute.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PunchDirective {
    pub token: String,
    pub target_addr: SocketAddr,
    pub attempt_deadline: Instant,
    pub syn_retries: u8,
}

#[derive(Debug, Clone)]
struct PendingPunchSlot {
    target_addr: SocketAddr,
    state: PunchSlotState,
    created_at: Instant,
    deadline: Instant,
}

/// Validate a hole-punch candidate `SocketAddr` via `monarr_core::net`.
///
/// Rejects loopback, link-local, cloud metadata, Teredo, NAT64 local-use, unspecified, multicast,
/// IP-scope-blocked addresses (RFC1918/CGNAT under `PublicOnly`), and ports `< 1024`.
pub fn validate_punch_peer_addr(addr: SocketAddr, scope: IpScopePolicy) -> Result<SocketAddr> {
    let ip: IpAddr = canonicalize_ip(addr.ip());
    if ip.is_loopback() {
        return Err(MonarrError::Policy(format!(
            "uTP punch rejected loopback address '{ip}'"
        )));
    }
    if is_link_local_or_metadata_ip(ip) {
        return Err(MonarrError::Policy(format!(
            "uTP punch rejected link-local/metadata address '{ip}'"
        )));
    }
    if is_ip_blocked(ip, scope) {
        return Err(MonarrError::Policy(format!(
            "uTP punch rejected address '{ip}' under {scope:?}"
        )));
    }
    if addr.port() < MIN_PUNCH_PORT {
        return Err(MonarrError::Policy(format!(
            "uTP punch rejected privileged/invalid port {}",
            addr.port()
        )));
    }
    Ok(SocketAddr::new(ip, addr.port()))
}

fn validate_punch_token(token: &str) -> Result<()> {
    if token.is_empty()
        || token.len() > MAX_PUNCH_TOKEN_LEN
        || !token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(MonarrError::Parse(
            "invalid uTP punch token (expected 1..=128 ASCII [A-Za-z0-9_-])".into(),
        ));
    }
    Ok(())
}

/// Pure deterministic state machine managing authenticated BEP-55-style uTP hole-punch slots.
pub struct UtpPunchCoordinator {
    cfg: UtpPunchConfig,
    slots: HashMap<String, PendingPunchSlot>,
    seen_tokens: HashMap<String, Instant>,
    peer_rates: HashMap<String, VecDeque<Instant>>,
    target_ip_rates: HashMap<IpAddr, VecDeque<Instant>>,
}

impl UtpPunchCoordinator {
    pub fn new(cfg: UtpPunchConfig) -> Self {
        Self {
            cfg,
            slots: HashMap::new(),
            seen_tokens: HashMap::new(),
            peer_rates: HashMap::new(),
            target_ip_rates: HashMap::new(),
        }
    }

    /// Number of currently tracked pending punch slots.
    pub fn active_slot_count(&self) -> usize {
        self.slots.len()
    }

    /// Look up the lifecycle state of a punch slot by token.
    pub fn slot_state(&self, token: &str) -> Option<PunchSlotState> {
        self.slots.get(token).map(|s| s.state)
    }

    /// Remove expired slots, stale seen tokens, and aged rate-limit buckets deterministically.
    pub fn gc_expired(&mut self, now: Instant) -> usize {
        let mut removed = 0usize;
        self.slots.retain(|_, slot| {
            let keep = now < slot.deadline
                && !matches!(
                    slot.state,
                    PunchSlotState::TimedOut | PunchSlotState::Failed
                );
            if !keep {
                removed += 1;
            }
            keep
        });
        let replay_retention = self.cfg.rate_limit_window.max(self.cfg.punch_timeout);
        self.seen_tokens
            .retain(|_, seen_at| now.saturating_duration_since(*seen_at) <= replay_retention);
        let window = self.cfg.rate_limit_window;
        self.peer_rates.retain(|_, q| {
            while let Some(&front) = q.front() {
                if now.saturating_duration_since(front) > window {
                    q.pop_front();
                } else {
                    break;
                }
            }
            !q.is_empty()
        });
        self.target_ip_rates.retain(|_, q| {
            while let Some(&front) = q.front() {
                if now.saturating_duration_since(front) > window {
                    q.pop_front();
                } else {
                    break;
                }
            }
            !q.is_empty()
        });
        removed
    }

    /// Verify `signal` swarm binding, token format, freshness window, Ed25519 signature, and
    /// `monarr_core::net` address constraints.
    pub fn validate_signal(
        &self,
        signal: &UtpPunchSignal,
        expected_signer_pubkey: &[u8; 32],
        now_unix_secs: i64,
    ) -> Result<SocketAddr> {
        if signal.swarm_id != self.cfg.swarm_id {
            return Err(MonarrError::Policy("uTP punch swarm_id mismatch".into()));
        }
        validate_punch_token(&signal.token)?;
        let age = now_unix_secs.saturating_sub(signal.issue_unix_secs);
        if age > self.cfg.signal_max_age_secs || age < -self.cfg.max_clock_skew_secs {
            return Err(MonarrError::Policy(
                "uTP punch signal timestamp outside freshness window".into(),
            ));
        }
        signal.verify_signature(expected_signer_pubkey)?;
        validate_punch_peer_addr(signal.peer_addr, self.cfg.ip_scope)
    }

    /// Validate and admit an inbound signed `0x85 UtpPunchSignal` from `peer_key`.
    pub fn register_inbound_signal(
        &mut self,
        peer_key: &str,
        signal: &UtpPunchSignal,
        expected_signer_pubkey: &[u8; 32],
        now: Instant,
        now_unix_secs: i64,
    ) -> Result<PunchDirective> {
        self.gc_expired(now);
        if peer_key.trim().is_empty() {
            return Err(MonarrError::Policy("uTP punch missing peer_key".into()));
        }
        let target_addr = self.validate_signal(signal, expected_signer_pubkey, now_unix_secs)?;

        if self.seen_tokens.contains_key(&signal.token) {
            return Err(MonarrError::Policy("replayed uTP punch token".into()));
        }
        let peer_q = self.peer_rates.entry(peer_key.to_string()).or_default();
        if peer_q.len() >= self.cfg.max_signals_per_peer_per_window {
            let retry_after_ms = peer_q
                .front()
                .map(|front| {
                    self.cfg
                        .rate_limit_window
                        .saturating_sub(now.saturating_duration_since(*front))
                        .as_millis() as u64
                })
                .unwrap_or(self.cfg.rate_limit_window.as_millis() as u64)
                .max(1);
            return Err(MonarrError::RateLimited { retry_after_ms });
        }
        let target_ip = target_addr.ip();
        let ip_q = self.target_ip_rates.entry(target_ip).or_default();
        if ip_q.len() >= self.cfg.max_signals_per_target_ip_per_window {
            let retry_after_ms = ip_q
                .front()
                .map(|front| {
                    self.cfg
                        .rate_limit_window
                        .saturating_sub(now.saturating_duration_since(*front))
                        .as_millis() as u64
                })
                .unwrap_or(self.cfg.rate_limit_window.as_millis() as u64)
                .max(1);
            return Err(MonarrError::RateLimited { retry_after_ms });
        }
        if self.slots.len() >= self.cfg.max_pending_slots {
            return Err(MonarrError::RateLimited {
                retry_after_ms: (self.cfg.punch_timeout.as_millis() as u64).max(1),
            });
        }

        // Commit state only after every validation & capacity check passes.
        if let Some(q) = self.peer_rates.get_mut(peer_key) {
            q.push_back(now);
        }
        if let Some(q) = self.target_ip_rates.get_mut(&target_ip) {
            q.push_back(now);
        }
        let deadline = now + self.cfg.punch_timeout;
        self.seen_tokens.insert(signal.token.clone(), now);
        self.slots.insert(
            signal.token.clone(),
            PendingPunchSlot {
                target_addr,
                state: PunchSlotState::AwaitingPeerSyn,
                created_at: now,
                deadline,
            },
        );
        Ok(PunchDirective {
            token: signal.token.clone(),
            target_addr,
            attempt_deadline: deadline,
            syn_retries: 3,
        })
    }

    /// Sign and track an outbound `0x85 UtpPunchSignal` advertising `advertised_addr`.
    pub fn initiate_outbound_signal(
        &mut self,
        signing_key: &SwarmSigningKey,
        token: impl Into<String>,
        advertised_addr: SocketAddr,
        now: Instant,
        now_unix_secs: i64,
    ) -> Result<UtpPunchSignal> {
        self.gc_expired(now);
        let token = token.into();
        validate_punch_token(&token)?;
        let validated_addr = validate_punch_peer_addr(advertised_addr, self.cfg.ip_scope)?;
        if self.seen_tokens.contains_key(&token) {
            return Err(MonarrError::Policy("duplicate uTP punch token".into()));
        }
        if self.slots.len() >= self.cfg.max_pending_slots {
            return Err(MonarrError::RateLimited {
                retry_after_ms: (self.cfg.punch_timeout.as_millis() as u64).max(1),
            });
        }
        let signal = UtpPunchSignal::sign(
            self.cfg.swarm_id,
            token.clone(),
            validated_addr,
            now_unix_secs,
            signing_key,
        )?;
        self.seen_tokens.insert(token.clone(), now);
        self.slots.insert(
            token,
            PendingPunchSlot {
                target_addr: validated_addr,
                state: PunchSlotState::AwaitingPeerSyn,
                created_at: now,
                deadline: now + self.cfg.punch_timeout,
            },
        );
        Ok(signal)
    }

    /// Advance a slot from `AwaitingPeerSyn` to `RendezvousSent` once the uTP SYN is transmitted.
    pub fn mark_syn_sent(&mut self, token: &str, now: Instant) -> Result<SocketAddr> {
        self.gc_expired(now);
        let slot = self
            .slots
            .get_mut(token)
            .ok_or_else(|| MonarrError::NotFound("uTP punch slot not found or expired".into()))?;
        if slot.state != PunchSlotState::AwaitingPeerSyn {
            return Err(MonarrError::Policy(format!(
                "invalid uTP punch state transition from {:?}",
                slot.state
            )));
        }
        let _ = slot.created_at;
        slot.state = PunchSlotState::RendezvousSent;
        Ok(slot.target_addr)
    }

    /// Mark a punch slot connected and remove it from pending capacity.
    pub fn mark_connected(&mut self, token: &str, now: Instant) -> Result<SocketAddr> {
        self.gc_expired(now);
        let slot = self
            .slots
            .remove(token)
            .ok_or_else(|| MonarrError::NotFound("uTP punch slot not found or expired".into()))?;
        Ok(slot.target_addr)
    }

    /// Mark a punch slot failed and release its capacity immediately.
    pub fn mark_failed(&mut self, token: &str) {
        self.slots.remove(token);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ssrf_and_port_validation_blocks_loopback_metadata_private_and_privileged_ports() {
        for blocked in [
            "127.0.0.1:45001",
            "[::1]:45001",
            "[::ffff:127.0.0.1]:45001",
            "169.254.169.254:45001",
            "100.100.100.200:45001",
            "[fe80::1]:45001",
            "[fd00:ec2::254]:45001",
            "[2001:0000:4136:e378:8000:63bf:5601:5601]:45001",
            "[64:ff9b:1::1]:45001",
            "10.0.0.1:45001",
            "192.168.1.2:45001",
            "100.64.0.1:45001",
            "0.0.0.0:45001",
            "224.0.0.1:45001",
            "8.8.8.8:0",
            "8.8.8.8:80",
            "8.8.8.8:443",
            "8.8.8.8:1023",
        ] {
            let addr: SocketAddr = blocked.parse().unwrap();
            assert!(
                validate_punch_peer_addr(addr, IpScopePolicy::PublicOnly).is_err(),
                "must reject {blocked}"
            );
        }

        // Loopback and metadata remain blocked even under AllowPrivateButBlockMetadata.
        for always_blocked in [
            "127.0.0.1:45001",
            "[::1]:45001",
            "169.254.169.254:45001",
            "100.100.100.200:45001",
        ] {
            let addr: SocketAddr = always_blocked.parse().unwrap();
            assert!(
                validate_punch_peer_addr(addr, IpScopePolicy::AllowPrivateButBlockMetadata)
                    .is_err(),
                "must always reject {always_blocked}"
            );
        }

        assert_eq!(
            validate_punch_peer_addr("8.8.8.8:45001".parse().unwrap(), IpScopePolicy::PublicOnly)
                .unwrap(),
            "8.8.8.8:45001".parse::<SocketAddr>().unwrap()
        );
        assert_eq!(
            validate_punch_peer_addr(
                "[::ffff:8.8.8.8]:45001".parse().unwrap(),
                IpScopePolicy::PublicOnly
            )
            .unwrap(),
            "8.8.8.8:45001".parse::<SocketAddr>().unwrap()
        );
        assert!(validate_punch_peer_addr(
            "[2001:4860:4860::8888]:45001".parse().unwrap(),
            IpScopePolicy::PublicOnly
        )
        .is_ok());
    }

    #[test]
    fn coordinator_enforces_signatures_freshness_replay_rate_limits_slot_caps_and_gc() {
        let swarm_id = [0x99u8; 32];
        let cfg = UtpPunchConfig {
            max_pending_slots: 2,
            punch_timeout: Duration::from_secs(10),
            max_signals_per_peer_per_window: 2,
            max_signals_per_target_ip_per_window: 2,
            rate_limit_window: Duration::from_secs(60),
            ..UtpPunchConfig::strict(swarm_id)
        };
        let mut coord = UtpPunchCoordinator::new(cfg);
        let sk = SwarmSigningKey::generate().unwrap();
        let other_sk = SwarmSigningKey::generate().unwrap();
        let t0 = Instant::now();
        let unix0 = 1_766_750_000i64;

        // Wrong signer / wrong swarm / stale timestamp rejected.
        let bad_sig = UtpPunchSignal::sign(
            swarm_id,
            "tok_bad_sig",
            "8.8.8.8:45001".parse().unwrap(),
            unix0,
            &other_sk,
        )
        .unwrap();
        assert!(coord
            .register_inbound_signal("peer-a", &bad_sig, &sk.public_key_bytes(), t0, unix0)
            .is_err());
        let stale = UtpPunchSignal::sign(
            swarm_id,
            "tok_stale",
            "8.8.8.8:45001".parse().unwrap(),
            unix0 - 31,
            &sk,
        )
        .unwrap();
        assert!(coord
            .register_inbound_signal("peer-a", &stale, &sk.public_key_bytes(), t0, unix0)
            .is_err());
        let future = UtpPunchSignal::sign(
            swarm_id,
            "tok_future",
            "8.8.8.8:45001".parse().unwrap(),
            unix0 + 11,
            &sk,
        )
        .unwrap();
        assert!(coord
            .register_inbound_signal("peer-a", &future, &sk.public_key_bytes(), t0, unix0)
            .is_err());
        let wrong_swarm = UtpPunchSignal::sign(
            [0x11; 32],
            "tok_wrong_swarm",
            "8.8.8.8:45001".parse().unwrap(),
            unix0,
            &sk,
        )
        .unwrap();
        assert!(coord
            .register_inbound_signal("peer-a", &wrong_swarm, &sk.public_key_bytes(), t0, unix0)
            .is_err());

        // Valid signal admitted and transitions AwaitingPeerSyn -> RendezvousSent -> connected.
        let sig1 = UtpPunchSignal::sign(
            swarm_id,
            "tok_1",
            "8.8.8.8:45001".parse().unwrap(),
            unix0,
            &sk,
        )
        .unwrap();
        let dir1 = coord
            .register_inbound_signal("peer-a", &sig1, &sk.public_key_bytes(), t0, unix0)
            .unwrap();
        assert_eq!(dir1.target_addr, "8.8.8.8:45001".parse().unwrap());
        assert_eq!(
            coord.slot_state("tok_1"),
            Some(PunchSlotState::AwaitingPeerSyn)
        );
        // Duplicate token replay rejected.
        assert!(coord
            .register_inbound_signal("peer-a", &sig1, &sk.public_key_bytes(), t0, unix0)
            .is_err());
        coord
            .mark_syn_sent("tok_1", t0 + Duration::from_secs(1))
            .unwrap();
        assert_eq!(
            coord.slot_state("tok_1"),
            Some(PunchSlotState::RendezvousSent)
        );

        // Fill slot #2 from same peer.
        let sig2 = UtpPunchSignal::sign(
            swarm_id,
            "tok_2",
            "1.1.1.1:45002".parse().unwrap(),
            unix0,
            &sk,
        )
        .unwrap();
        coord
            .register_inbound_signal("peer-a", &sig2, &sk.public_key_bytes(), t0, unix0)
            .unwrap();
        assert_eq!(coord.active_slot_count(), 2);

        // 3rd signal from peer-a rejected by per-peer rate limit (and slot cap).
        let sig3 = UtpPunchSignal::sign(
            swarm_id,
            "tok_3",
            "9.9.9.9:45003".parse().unwrap(),
            unix0,
            &sk,
        )
        .unwrap();
        assert!(matches!(
            coord.register_inbound_signal("peer-a", &sig3, &sk.public_key_bytes(), t0, unix0),
            Err(MonarrError::RateLimited { .. })
        ));
        // Distinct peer-b rejected by bounded slot table cap (2).
        assert!(matches!(
            coord.register_inbound_signal("peer-b", &sig3, &sk.public_key_bytes(), t0, unix0),
            Err(MonarrError::RateLimited { .. })
        ));

        // Deterministic timeout GC frees both expired slots.
        let t_exp = t0 + Duration::from_secs(11);
        assert_eq!(coord.gc_expired(t_exp), 2);
        assert_eq!(coord.active_slot_count(), 0);
        assert!(coord.mark_connected("tok_1", t_exp).is_err());

        // Distinct peer-b can now register cleanly, and per-target-IP cap blocks reflection flood.
        let sig4 = UtpPunchSignal::sign(
            swarm_id,
            "tok_4",
            "9.9.9.9:45004".parse().unwrap(),
            unix0 + 11,
            &sk,
        )
        .unwrap();
        let sig5 = UtpPunchSignal::sign(
            swarm_id,
            "tok_5",
            "9.9.9.9:45005".parse().unwrap(),
            unix0 + 11,
            &sk,
        )
        .unwrap();
        let sig6 = UtpPunchSignal::sign(
            swarm_id,
            "tok_6",
            "9.9.9.9:45006".parse().unwrap(),
            unix0 + 11,
            &sk,
        )
        .unwrap();
        coord
            .register_inbound_signal("peer-b", &sig4, &sk.public_key_bytes(), t_exp, unix0 + 11)
            .unwrap();
        coord
            .register_inbound_signal("peer-c", &sig5, &sk.public_key_bytes(), t_exp, unix0 + 11)
            .unwrap();
        coord.mark_connected("tok_4", t_exp).unwrap();
        assert!(matches!(
            coord.register_inbound_signal(
                "peer-d",
                &sig6,
                &sk.public_key_bytes(),
                t_exp,
                unix0 + 11
            ),
            Err(MonarrError::RateLimited { .. })
        ));
    }
}
