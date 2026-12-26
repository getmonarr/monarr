use crate::config::{BtNativeConfig, PrivateTrackerMode};
use crate::metainfo::TorrentMetainfo;
use monarr_core::{MonarrError, Result};
use rand::RngExt;
use serde::{Deserialize, Serialize};
use tracing::warn;

pub use monarr_core::{
    host_matches_domain, is_immutable_btn_tracker_domain, is_strict_whitelist_tracker_domain,
    IMMUTABLE_BTN_TRACKER_DOMAINS, STRICT_WHITELIST_TRACKER_DOMAINS,
};

/// Authorization mode binding a torrent policy to standard BitTorrent vs `MonarrSwarm`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SwarmMode {
    /// Standard BitTorrent swarm policy (public or BEP-27 private).
    #[default]
    Standard,
    /// Authenticated Monarr Mycelium (`MonarrSwarm`) private swarm bound to `swarm_id`.
    /// BTN/PTP and all strict-whitelist tracker domains are immutably refused.
    AuthorizedPrivate { swarm_id: [u8; 32] },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwarmPolicy {
    pub is_private: bool,
    pub dht_enabled: bool,
    pub pex_enabled: bool,
    pub lsd_enabled: bool,
    pub bep10_enabled: bool,
    pub metadata_exchange_enabled: bool,
    pub webseed_enabled: bool,
    pub allow_fallback_trackers: bool,
    #[serde(default)]
    pub mode: SwarmMode,
}

impl SwarmPolicy {
    /// Derive swarm capabilities honoring BEP-27 (`private=1`) and global strict-mode config.
    pub fn derive(meta: &TorrentMetainfo, cfg: &BtNativeConfig) -> Self {
        Self::derive_with_strict(
            meta,
            cfg,
            cfg.private_tracker_mode == PrivateTrackerMode::AlwaysStrict,
        )
    }

    /// Construct a locked-down policy bound to an authorized `MonarrSwarm`.
    pub const fn authorized_private(swarm_id: [u8; 32]) -> Self {
        Self {
            is_private: true,
            dht_enabled: false,
            pex_enabled: false,
            lsd_enabled: false,
            bep10_enabled: false,
            metadata_exchange_enabled: false,
            webseed_enabled: false,
            allow_fallback_trackers: false,
            mode: SwarmMode::AuthorizedPrivate { swarm_id },
        }
    }

    /// Derive a fail-closed `AuthorizedPrivate` policy for `MonarrSwarm`.
    ///
    /// Dual-enforces BTN/PTP (`broadcasthe.net`, `landof.tv`, `passthepopcorn.me`) and all
    /// strict-whitelist tracker refusal regardless of config overrides, requires BEP-27
    /// `private=1`, rejects zero `swarm_id`, and hard-disables all public discovery flags.
    pub fn derive_authorized_private(
        meta: &TorrentMetainfo,
        swarm_id: [u8; 32],
        cfg: &BtNativeConfig,
    ) -> Result<Self> {
        check_authorized_private_torrent(meta, &swarm_id)?;
        for raw_url in meta.all_announce_urls() {
            let host = parse_normalized_tracker_host(&raw_url)?;
            for blocked in &cfg.blocked_trackers {
                if host_matches_domain(&host, blocked) {
                    return Err(MonarrError::Policy(format!(
                        "AuthorizedPrivate swarm refused blocked tracker domain '{host}'"
                    )));
                }
            }
        }
        Ok(Self::authorized_private(swarm_id))
    }

    /// Derive policy for an explicit [`SwarmMode`].
    pub fn derive_for_mode(
        meta: &TorrentMetainfo,
        mode: SwarmMode,
        cfg: &BtNativeConfig,
        strict_mode: bool,
    ) -> Result<Self> {
        match mode {
            SwarmMode::Standard => Ok(Self::derive_with_strict(meta, cfg, strict_mode)),
            SwarmMode::AuthorizedPrivate { swarm_id } => {
                Self::derive_authorized_private(meta, swarm_id, cfg)
            }
        }
    }

    /// Derive swarm capabilities honoring BEP-27 (`private=1`), strict-whitelist domains,
    /// and whether the engine's global private-tracker kill-switch is currently engaged.
    pub fn derive_with_strict(
        meta: &TorrentMetainfo,
        cfg: &BtNativeConfig,
        strict_mode: bool,
    ) -> Self {
        let strict_domain = has_strict_whitelist_domain(meta);
        if meta.is_private || strict_domain {
            if cfg.allow_private_override {
                warn!("ignoring deprecated allow_private_override=true; BEP-27 private=1 isolation is mandatory");
            }
            Self {
                is_private: true,
                dht_enabled: false,
                pex_enabled: false,
                lsd_enabled: false,
                bep10_enabled: false,
                metadata_exchange_enabled: false,
                webseed_enabled: false,
                allow_fallback_trackers: false,
                mode: SwarmMode::Standard,
            }
        } else if strict_mode || !crate::PUBLIC_DISCOVERY_COMPILED {
            if !crate::PUBLIC_DISCOVERY_COMPILED
                && (cfg.enable_dht_public
                    || cfg.enable_pex_public
                    || cfg.enable_lsd_public
                    || cfg.enable_webseeds_public
                    || cfg.private_tracker_mode == PrivateTrackerMode::PublicAllowed)
            {
                warn!(
                    "public discovery features are not compiled in (bt-public-discovery disabled); ignoring public discovery config flags"
                );
            }
            Self {
                is_private: false,
                dht_enabled: false,
                pex_enabled: false,
                lsd_enabled: false,
                bep10_enabled: false,
                metadata_exchange_enabled: false,
                webseed_enabled: false,
                allow_fallback_trackers: true,
                mode: SwarmMode::Standard,
            }
        } else {
            let metadata_exchange_enabled = true;
            Self {
                is_private: false,
                dht_enabled: cfg.enable_dht_public,
                pex_enabled: cfg.enable_pex_public,
                lsd_enabled: cfg.enable_lsd_public,
                bep10_enabled: cfg.enable_pex_public || metadata_exchange_enabled,
                metadata_exchange_enabled,
                webseed_enabled: cfg.enable_webseeds_public && !meta.url_list.is_empty(),
                allow_fallback_trackers: true,
                mode: SwarmMode::Standard,
            }
        }
    }
}

/// Dual-enforced immutable tracker URL check for `AuthorizedPrivate` / `MonarrSwarm` torrents.
///
/// Refuses zero `swarm_id`, unparseable URLs, immutable BTN domains (`broadcasthe.net`,
/// `landof.tv`), and ALL strict-whitelist tracker domains (`passthepopcorn.me`, etc.) with zero
/// override or approval exemption.
pub fn check_authorized_private_url(raw_url: &str, swarm_id: &[u8; 32]) -> Result<()> {
    if swarm_id.iter().all(|&b| b == 0) {
        return Err(MonarrError::Policy(
            "AuthorizedPrivate swarm requires non-zero swarm_id".into(),
        ));
    }
    check_swarm_endpoint(raw_url)
}

/// Validate a private endpoint before a swarm identity is available (manifest routing).
pub fn check_swarm_endpoint(raw_url: &str) -> Result<()> {
    if !raw_url.is_ascii() || raw_url.contains(['\\', '@']) {
        return Err(MonarrError::Policy("ambiguous swarm URL".into()));
    }
    let normalized_host = parse_normalized_tracker_host(raw_url)?;
    if is_immutable_btn_tracker_domain(&normalized_host)
        || is_strict_whitelist_tracker_domain(&normalized_host)
    {
        return Err(MonarrError::Policy(format!(
            "AuthorizedPrivate / MonarrSwarm immutably refused external tracker domain '{normalized_host}'"
        )));
    }
    Ok(())
}

/// Dual-enforced immutable torrent admission check for `AuthorizedPrivate` / `MonarrSwarm`.
pub fn check_authorized_private_torrent(meta: &TorrentMetainfo, swarm_id: &[u8; 32]) -> Result<()> {
    if swarm_id.iter().all(|&b| b == 0) {
        return Err(MonarrError::Policy(
            "AuthorizedPrivate swarm requires non-zero swarm_id".into(),
        ));
    }
    if !meta.is_private {
        return Err(MonarrError::Policy(format!(
            "AuthorizedPrivate / MonarrSwarm refused non-private torrent '{}' ({})",
            meta.name, meta.info_hash_v1_hex
        )));
    }
    if !meta.url_list.is_empty() {
        return Err(MonarrError::Policy(
            "AuthorizedPrivate refuses web seeds".into(),
        ));
    }
    for raw_url in meta.all_announce_urls() {
        check_authorized_private_url(&raw_url, swarm_id)?;
        if !raw_url
            .to_ascii_lowercase()
            .starts_with("monarr-swarm+https://")
        {
            return Err(MonarrError::Policy(
                "AuthorizedPrivate refuses external trackers".into(),
            ));
        }
    }
    Ok(())
}

/// Returns `true` if any announce URL belongs to a strict-whitelist private tracker domain.
pub fn has_strict_whitelist_domain(meta: &TorrentMetainfo) -> bool {
    for raw_url in meta.all_announce_urls() {
        let Ok(parsed) = url::Url::parse(&raw_url) else {
            continue;
        };
        let Some(host) = parsed.host_str() else {
            continue;
        };
        if is_strict_whitelist_tracker_domain(host) {
            return true;
        }
    }
    false
}

/// Heuristic detector for private tracker announce URLs carrying passkeys/auth tokens.
pub fn looks_like_private_tracker_url(raw_url: &str) -> bool {
    let Ok(parsed) = url::Url::parse(raw_url.trim()) else {
        return false;
    };
    if let Some(host) = parsed.host_str() {
        if is_strict_whitelist_tracker_domain(host) {
            return true;
        }
    }
    for (k, v) in parsed.query_pairs() {
        let kl = k.to_ascii_lowercase();
        if matches!(kl.as_str(), "passkey" | "pid" | "authkey" | "torrent_pass") && !v.is_empty() {
            return true;
        }
    }
    for seg in parsed.path().split('/') {
        if seg.len() >= 24
            && seg
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
            && seg.bytes().any(|b| b.is_ascii_digit())
        {
            return true;
        }
    }
    false
}

/// Returns `true` if a torrent is private (`private=1`), targets a strict-whitelist domain,
/// or carries a private-tracker passkey announce URL.
pub fn is_private_or_restricted_torrent(meta: &TorrentMetainfo) -> bool {
    meta.is_private
        || has_strict_whitelist_domain(meta)
        || meta
            .all_announce_urls()
            .iter()
            .any(|u| looks_like_private_tracker_url(u))
}

/// Hard-block private torrents and private trackers whenever the binary was compiled
/// with `bt-public-discovery` (benchmark-only builds must never contact private trackers).
pub fn check_public_discovery_quarantine(meta: &TorrentMetainfo) -> Result<()> {
    if crate::PUBLIC_DISCOVERY_COMPILED && is_private_or_restricted_torrent(meta) {
        return Err(MonarrError::Policy(
            "private torrent/tracker hard-blocked: binary compiled with bt-public-discovery (benchmark-only)"
                .to_string(),
        ));
    }
    Ok(())
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn decode_percent_host_component(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hi = hex_nibble(bytes[i + 1])?;
            let lo = hex_nibble(bytes[i + 2])?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn parse_normalized_tracker_host(raw_url: &str) -> Result<String> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() || trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(MonarrError::Policy(format!(
            "rejected malformed tracker URL '{}'",
            monarr_core::redact_url_secrets(trimmed)
        )));
    }
    // Parse manually before URL normalization because WHATWG url::Url skips percent-decoding,
    // IDNA, and IPv4 canonicalization on non-special schemes such as `monarr-swarm+https://`.
    let Some((scheme, rest)) = trimmed.split_once("://") else {
        return Err(MonarrError::Policy(format!(
            "rejected unparseable tracker URL '{}': missing '://'",
            monarr_core::redact_url_secrets(trimmed)
        )));
    };
    let scheme_bytes = scheme.as_bytes();
    if scheme_bytes.is_empty()
        || !scheme_bytes[0].is_ascii_alphabetic()
        || !scheme_bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
    {
        return Err(MonarrError::Policy(format!(
            "rejected tracker URL '{}' with invalid scheme",
            monarr_core::redact_url_secrets(trimmed)
        )));
    }
    let authority = rest.split(['/', '\\', '?', '#']).next().unwrap_or("");
    let host_port = authority.rsplit('@').next().unwrap_or(authority).trim();
    if host_port.is_empty() {
        return Err(MonarrError::Policy(format!(
            "rejected tracker URL '{}' missing host",
            monarr_core::redact_url_secrets(trimmed)
        )));
    }
    let decoded = if host_port.contains('%') {
        decode_percent_host_component(host_port).ok_or_else(|| {
            MonarrError::Policy(format!(
                "rejected tracker URL '{}' with invalid percent-encoding in host",
                monarr_core::redact_url_secrets(trimmed)
            ))
        })?
    } else {
        host_port.to_string()
    };
    if decoded.chars().any(|c| {
        c.is_control() || c.is_whitespace() || matches!(c, '%' | '/' | '\\' | '?' | '#' | '@')
    }) {
        return Err(MonarrError::Policy(format!(
            "rejected tracker URL '{}' with forbidden decoded host character",
            monarr_core::redact_url_secrets(trimmed)
        )));
    }
    let parsed = url::Url::parse(&format!("http://{decoded}/")).map_err(|e| {
        MonarrError::Policy(format!(
            "rejected unparseable tracker URL '{}': {e}",
            monarr_core::redact_url_secrets(trimmed)
        ))
    })?;
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.path() != "/"
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err(MonarrError::Policy(format!(
            "rejected tracker URL '{}' with ambiguous authority",
            monarr_core::redact_url_secrets(trimmed)
        )));
    }
    let host = parsed.host_str().ok_or_else(|| {
        MonarrError::Policy(format!(
            "rejected tracker URL '{}' missing host",
            monarr_core::redact_url_secrets(trimmed)
        ))
    })?;
    let normalized_host = host.trim().trim_end_matches('.').to_ascii_lowercase();
    if normalized_host.is_empty() || normalized_host.contains('%') {
        return Err(MonarrError::Policy(format!(
            "rejected tracker URL '{}' with empty or encoded host",
            monarr_core::redact_url_secrets(trimmed)
        )));
    }
    Ok(normalized_host)
}

/// Fail-closed interlock preventing unapproved `native_bt` announces to a single tracker URL
/// targeting a strict-whitelist private tracker domain (BTN domains are immutably blocked).
pub fn check_strict_whitelist_url(
    raw_url: &str,
    approved_private_trackers: &[String],
) -> Result<()> {
    let normalized_host = parse_normalized_tracker_host(raw_url)?;
    if is_immutable_btn_tracker_domain(&normalized_host) {
        return Err(MonarrError::Policy(format!(
            "native_bt strict-whitelist interlock immutably blocked BTN tracker domain '{normalized_host}'; route via bt-external (qBittorrent/Transmission)"
        )));
    }
    if is_strict_whitelist_tracker_domain(&normalized_host) {
        let approved = approved_private_trackers
            .iter()
            .any(|a| host_matches_domain(&normalized_host, a));
        if !approved {
            return Err(MonarrError::Policy(format!(
                "native_bt strict-whitelist interlock blocked unapproved tracker domain '{normalized_host}'; route via bt-external until staff whitelisting is granted"
            )));
        }
    }
    Ok(())
}

/// Fail-closed interlock preventing unapproved `native_bt` announces to strict-whitelist private trackers.
pub fn check_strict_whitelist_interlock(
    meta: &TorrentMetainfo,
    approved_private_trackers: &[String],
) -> Result<()> {
    for raw_url in meta.all_announce_urls() {
        check_strict_whitelist_url(&raw_url, approved_private_trackers)?;
    }
    Ok(())
}

/// Enforce tracker URL policy against live or configured fields:
/// - Fail closed on unparseable URL, missing host, or empty normalized host.
/// - Unconditionally block immutable BTN tracker domains (`broadcasthe.net`, `landof.tv`).
/// - Enforce strict-whitelist domains unless `acknowledge_strict_whitelist_override == true` AND
///   either `use_default_strict_whitelist == false` or host matches `approved_private_trackers`.
/// - Always enforce `blocked_trackers` unless host matches `approved_private_trackers`.
pub fn check_tracker_url_policy_fields(
    raw_url: &str,
    use_default_strict_whitelist: bool,
    acknowledge_strict_whitelist_override: bool,
    blocked_trackers: &[String],
    approved_private_trackers: &[String],
) -> Result<()> {
    let normalized_host = parse_normalized_tracker_host(raw_url)?;
    if is_immutable_btn_tracker_domain(&normalized_host) {
        return Err(MonarrError::Policy(format!(
            "native_bt strict-whitelist interlock immutably blocked BTN tracker domain '{normalized_host}'; route via bt-external (qBittorrent/Transmission)"
        )));
    }
    if is_strict_whitelist_tracker_domain(&normalized_host) {
        let approved = approved_private_trackers
            .iter()
            .any(|a| host_matches_domain(&normalized_host, a));
        let override_granted =
            acknowledge_strict_whitelist_override && (!use_default_strict_whitelist || approved);
        if !override_granted {
            return Err(MonarrError::Policy(format!(
                "native_bt strict-whitelist interlock blocked unapproved tracker domain '{normalized_host}'; route via bt-external or set bt_native.acknowledge_strict_whitelist_override = true after explicit staff whitelisting"
            )));
        }
    }
    for blocked in blocked_trackers {
        if host_matches_domain(&normalized_host, blocked) {
            let approved = approved_private_trackers
                .iter()
                .any(|a| host_matches_domain(&normalized_host, a));
            if !approved {
                return Err(MonarrError::Policy(format!(
                    "tracker domain '{normalized_host}' is blocked by bt_native.blocked_trackers; remove it from blocked_trackers or explicitly approve it in approved_private_trackers"
                )));
            }
        }
    }
    Ok(())
}

/// Enforce configured tracker URL policy:
/// - Immutably blocks BTN domains (`broadcasthe.net`, `landof.tv`) under all configurations.
/// - Requires `cfg.acknowledge_strict_whitelist_override == true` before honoring
///   `cfg.use_default_strict_whitelist == false` or `cfg.approved_private_trackers` exemptions
///   for non-BTN strict-whitelist domains (`passthepopcorn.me`).
/// - Always enforces `cfg.blocked_trackers` (trailing-dot trimmed, case-insensitive, subdomain-safe)
///   unless explicitly listed in `cfg.approved_private_trackers`.
pub fn check_tracker_url_policy(raw_url: &str, cfg: &BtNativeConfig) -> Result<()> {
    check_tracker_url_policy_fields(
        raw_url,
        cfg.use_default_strict_whitelist,
        cfg.acknowledge_strict_whitelist_override,
        &cfg.blocked_trackers,
        &cfg.approved_private_trackers,
    )
}

/// Enforce `check_tracker_url_policy` across every announce URL in `meta`.
pub fn check_tracker_policy(meta: &TorrentMetainfo, cfg: &BtNativeConfig) -> Result<()> {
    for raw_url in meta.all_announce_urls() {
        check_tracker_url_policy(&raw_url, cfg)?;
    }
    Ok(())
}

/// Reject non-private (`private=0`) torrents when `cfg.require_private_torrents` is enabled.
pub fn check_private_only_admission(meta: &TorrentMetainfo, cfg: &BtNativeConfig) -> Result<()> {
    if cfg.require_private_torrents && !meta.is_private {
        return Err(MonarrError::Policy(format!(
            "refusing non-private torrent '{}' ({}) because require_private_torrents = true; provide a BEP-27 private=1 .torrent or set bt_native.require_private_torrents = false",
            meta.name, meta.info_hash_v1_hex
        )));
    }
    Ok(())
}

/// Compile-time HTTP `User-Agent` derived directly from `CARGO_PKG_VERSION`.
pub const ENGINE_WIRE_UA: &str = concat!("Monarr/", env!("CARGO_PKG_VERSION"));

const fn parse_semver_part(
    bytes: &[u8],
    start: usize,
    end: usize,
) -> std::result::Result<u16, &'static str> {
    if start >= end {
        return Err("empty version component");
    }
    if end - start > 1 && bytes[start] == b'0' {
        return Err("leading zero in version component");
    }
    let mut val: u16 = 0;
    let mut i = start;
    while i < end {
        let b = bytes[i];
        if !b.is_ascii_digit() {
            return Err("non-digit character in version (prerelease/build suffixes are forbidden)");
        }
        val = val * 10 + (b - b'0') as u16;
        if val > 999 {
            return Err("version component exceeds bounds");
        }
        i += 1;
    }
    Ok(val)
}

/// Parse numeric `M.m.p` semver (`M <= 9`, `m <= 9`, `p <= 99`) into `-MN<M><m><pp>-` bytes.
pub const fn parse_wire_peer_id_prefix_bytes(
    version: &str,
) -> std::result::Result<[u8; 8], &'static str> {
    let bytes = version.as_bytes();
    let mut dot1: Option<usize> = None;
    let mut dot2: Option<usize> = None;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'.' {
            if dot1.is_none() {
                dot1 = Some(i);
            } else if dot2.is_none() {
                dot2 = Some(i);
            } else {
                return Err("expected exactly three dot-separated components 'M.m.p'");
            }
        }
        i += 1;
    }
    let (Some(d1), Some(d2)) = (dot1, dot2) else {
        return Err("expected three dot-separated components 'M.m.p'");
    };
    let major = match parse_semver_part(bytes, 0, d1) {
        Ok(v) => v,
        Err(e) => return Err(e),
    };
    let minor = match parse_semver_part(bytes, d1 + 1, d2) {
        Ok(v) => v,
        Err(e) => return Err(e),
    };
    let patch = match parse_semver_part(bytes, d2 + 1, bytes.len()) {
        Ok(v) => v,
        Err(e) => return Err(e),
    };
    if major > 9 {
        return Err("major version must be <= 9 for 4-digit -MNxxxx- peer_id");
    }
    if minor > 9 {
        return Err("minor version must be <= 9 for 4-digit -MNxxxx- peer_id");
    }
    if patch > 99 {
        return Err("patch version must be <= 99 for 4-digit -MNxxxx- peer_id");
    }
    Ok([
        b'-',
        b'M',
        b'N',
        b'0' + major as u8,
        b'0' + minor as u8,
        b'0' + (patch / 10) as u8,
        b'0' + (patch % 10) as u8,
        b'-',
    ])
}

/// Compile-time `-MNxxxx-` Peer-ID prefix bytes when `CARGO_PKG_VERSION` is a valid `M.m.p`.
pub const ENGINE_WIRE_PEER_ID_PREFIX_BYTES: Option<[u8; 8]> =
    match parse_wire_peer_id_prefix_bytes(env!("CARGO_PKG_VERSION")) {
        Ok(bytes) => Some(bytes),
        Err(_) => None,
    };

/// Derive immutable `(Monarr/M.m.p, -MNxxxx-)` wire identity for an arbitrary semver string.
pub fn derive_wire_identity_for_version(version: &str) -> Result<(String, String)> {
    let prefix_bytes = parse_wire_peer_id_prefix_bytes(version).map_err(|reason| {
        MonarrError::Policy(format!(
            "invalid release version '{version}' for immutable Monarr wire identity: {reason}; expected numeric 'M.m.p' with M<=9, m<=9, p<=99"
        ))
    })?;
    let ua = format!("Monarr/{version}");
    validate_honest_user_agent(&ua)?;
    let prefix = String::from_utf8(prefix_bytes.to_vec()).map_err(|e| {
        MonarrError::Policy(format!(
            "non-UTF8 peer_id prefix derived from '{version}': {e}"
        ))
    })?;
    Ok((ua, prefix))
}

/// Return the compile-time HTTP `User-Agent` string derived from `CARGO_PKG_VERSION`.
pub fn compiled_wire_user_agent() -> &'static str {
    ENGINE_WIRE_UA
}

/// Return the compile-time `-MNxxxx-` Peer-ID prefix derived from `CARGO_PKG_VERSION`.
pub fn compiled_peer_id_prefix() -> Result<String> {
    derive_wire_identity_for_version(env!("CARGO_PKG_VERSION")).map(|(_, prefix)| prefix)
}

/// Return the compile-time `(User-Agent, Peer-ID prefix)` pair derived from `CARGO_PKG_VERSION`.
pub fn compiled_wire_identity() -> Result<(String, String)> {
    derive_wire_identity_for_version(env!("CARGO_PKG_VERSION"))
}

/// Validate strict immutable `Monarr/X.Y.Z` HTTP User-Agent format.
pub fn validate_honest_user_agent(ua: &str) -> Result<()> {
    let rest = ua.strip_prefix("Monarr/").ok_or_else(|| {
        MonarrError::Policy(format!(
            "refusing non-Monarr User-Agent '{ua}'; expected 'Monarr/<major>.<minor>.<patch>'"
        ))
    })?;
    let mut parts = rest.split('.');
    let valid = matches!(
        (parts.next(), parts.next(), parts.next(), parts.next()),
        (Some(a), Some(b), Some(c), None)
            if !a.is_empty()
                && !b.is_empty()
                && !c.is_empty()
                && a.bytes().all(|x| x.is_ascii_digit())
                && b.bytes().all(|x| x.is_ascii_digit())
                && c.bytes().all(|x| x.is_ascii_digit())
    );
    if !valid {
        return Err(MonarrError::Policy(format!(
            "refusing malformed User-Agent '{ua}'; expected 'Monarr/<major>.<minor>.<patch>'"
        )));
    }
    Ok(())
}

/// Generate a valid 20-byte honest Monarr Peer-ID strictly enforcing `-MN[0-9]{4}-`.
pub fn generate_honest_peer_id(prefix: &str) -> Result<[u8; 20]> {
    let bytes = prefix.as_bytes();
    let valid_prefix = bytes.len() == 8
        && bytes.starts_with(b"-MN")
        && bytes[3..7].iter().all(u8::is_ascii_digit)
        && bytes[7] == b'-';
    if !valid_prefix {
        return Err(MonarrError::Policy(format!(
            "refusing invalid BitTorrent Peer-ID prefix '{prefix}'; strictly require '-MNxxxx-' (e.g. '-MN0100-')"
        )));
    }
    let mut id = [0u8; 20];
    id[..bytes.len()].copy_from_slice(bytes);
    let mut rng = rand::rng();
    const ALPHABET: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
    for slot in &mut id[bytes.len()..] {
        let idx = rng.random_range(0..ALPHABET.len());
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
        assert!(generate_honest_peer_id("-MNabcd-").is_err());
        assert!(generate_honest_peer_id("-MN010-").is_err());
        let id = generate_honest_peer_id("-MN0100-").unwrap();
        assert!(id.starts_with(b"-MN0100-"));
    }

    #[test]
    fn validates_honest_user_agent_format() {
        assert!(validate_honest_user_agent("Monarr/0.1.0").is_ok());
        assert!(validate_honest_user_agent("Monarr/12.34.56").is_ok());
        assert!(validate_honest_user_agent("qBittorrent/4.6.5").is_err());
        assert!(validate_honest_user_agent("Monarr/0.1").is_err());
        assert!(validate_honest_user_agent("Monarr/0.1.0-alpha").is_err());
    }

    #[test]
    fn bep27_private_torrent_ignores_override() {
        let meta = sample_torrent(1);
        let cfg = BtNativeConfig {
            enable_dht_public: true,
            enable_pex_public: true,
            enable_lsd_public: true,
            allow_private_override: true,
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
    fn strict_whitelist_interlock_blocks_btn_and_ptp_unless_approved() {
        let mut meta = sample_torrent(1);
        meta.announce = Some("https://landof.tv/abc123/announce".to_string());
        meta.announce_list = vec![vec!["https://landof.tv/abc123/announce".to_string()]];
        assert!(check_strict_whitelist_interlock(&meta, &[]).is_err());
        assert!(check_strict_whitelist_interlock(&meta, &["broadcasthe.net".to_string()]).is_err());
        // BTN domains remain immutably blocked even if listed in approved_private_trackers.
        assert!(check_strict_whitelist_interlock(&meta, &["landof.tv".to_string()]).is_err());

        meta.announce = Some("https://please.passthepopcorn.me/xyz/announce".to_string());
        meta.announce_list = vec![vec![
            "https://please.passthepopcorn.me/xyz/announce".to_string()
        ]];
        assert!(check_strict_whitelist_interlock(&meta, &[]).is_err());
        assert!(meta.announce.is_some());
        assert!(
            check_strict_whitelist_interlock(&meta, &["passthepopcorn.me".to_string()]).is_ok()
        );
    }

    #[test]
    fn three_layer_strict_mode_and_whitelist_gate_bep10_dht_pex() {
        let mut pub_meta = sample_torrent(0);
        pub_meta.is_private = false;
        pub_meta.announce = Some("https://tracker.opentrackr.org:1337/announce".into());
        pub_meta.announce_list = vec![];

        let cfg = BtNativeConfig {
            enable_dht_public: true,
            enable_pex_public: true,
            enable_lsd_public: true,
            private_tracker_mode: crate::config::PrivateTrackerMode::PublicAllowed,
            ..Default::default()
        };
        let pub_pol = SwarmPolicy::derive_with_strict(&pub_meta, &cfg, false);
        #[cfg(feature = "bt-public-discovery")]
        assert!(pub_pol.dht_enabled && pub_pol.pex_enabled && pub_pol.bep10_enabled);
        #[cfg(not(feature = "bt-public-discovery"))]
        assert!(
            !pub_pol.dht_enabled
                && !pub_pol.pex_enabled
                && !pub_pol.lsd_enabled
                && !pub_pol.bep10_enabled
                && !pub_pol.metadata_exchange_enabled
                && !pub_pol.webseed_enabled
        );

        // Runtime kill-switch or AlwaysStrict locks down even public torrents.
        let strict_pol = SwarmPolicy::derive_with_strict(&pub_meta, &cfg, true);
        assert!(!strict_pol.dht_enabled && !strict_pol.pex_enabled && !strict_pol.bep10_enabled);

        let always_strict_cfg = BtNativeConfig {
            private_tracker_mode: crate::config::PrivateTrackerMode::AlwaysStrict,
            ..cfg
        };
        let always_pol = SwarmPolicy::derive(&pub_meta, &always_strict_cfg);
        assert!(!always_pol.dht_enabled && !always_pol.pex_enabled && !always_pol.bep10_enabled);

        // Unmarked strict-whitelist domain (even if private=0) forces full isolation.
        let mut btn_meta = sample_torrent(0);
        btn_meta.is_private = false;
        btn_meta.announce = Some("https://landof.tv/passkey/announce".into());
        assert!(has_strict_whitelist_domain(&btn_meta));
        let btn_pol = SwarmPolicy::derive_with_strict(&btn_meta, &always_strict_cfg, false);
        assert!(btn_pol.is_private && !btn_pol.dht_enabled && !btn_pol.bep10_enabled);
    }

    #[test]
    fn public_discovery_quarantine_and_passkey_url_detection() {
        assert!(looks_like_private_tracker_url(
            "https://tracker.example/0123456789abcdef0123456789abcdef/announce"
        ));
        assert!(looks_like_private_tracker_url(
            "https://tracker.example/announce.php?passkey=abc123"
        ));
        assert!(looks_like_private_tracker_url("https://landof.tv/announce"));
        assert!(!looks_like_private_tracker_url(
            "https://tracker.opentrackr.org:1337/announce"
        ));
        assert!(!looks_like_private_tracker_url(
            "http://127.0.0.1:8080/announce"
        ));

        let mut priv_meta = sample_torrent(1);
        priv_meta.announce = Some("http://127.0.0.1:8080/announce".into());
        let mut passkey_meta = sample_torrent(0);
        passkey_meta.is_private = false;
        passkey_meta.announce = Some("https://tracker.example/announce?passkey=secret123".into());
        let mut pub_meta = sample_torrent(0);
        pub_meta.is_private = false;
        pub_meta.announce = Some("https://tracker.opentrackr.org:1337/announce".into());

        if crate::PUBLIC_DISCOVERY_COMPILED {
            assert!(check_public_discovery_quarantine(&priv_meta).is_err());
            assert!(check_public_discovery_quarantine(&passkey_meta).is_err());
            assert!(check_public_discovery_quarantine(&pub_meta).is_ok());
        } else {
            assert!(check_public_discovery_quarantine(&priv_meta).is_ok());
            assert!(check_public_discovery_quarantine(&passkey_meta).is_ok());
        }
    }

    #[test]
    fn strict_whitelist_blocks_trailing_dot_fqdn_and_rejects_subdomain_approval() {
        let mut meta = sample_torrent(0);
        meta.is_private = false;
        meta.announce = Some("https://landof.tv./abc123/announce".to_string());
        meta.announce_list = vec![vec!["https://landof.tv./abc123/announce".to_string()]];
        assert!(has_strict_whitelist_domain(&meta));
        assert!(looks_like_private_tracker_url(
            "https://landof.tv./abc123/announce"
        ));
        assert!(check_strict_whitelist_interlock(&meta, &[]).is_err());
        assert!(check_strict_whitelist_interlock(&meta, &["landof.tv".to_string()]).is_err());

        let mut btn = sample_torrent(1);
        btn.announce = Some("https://broadcasthe.net./announce".to_string());
        btn.announce_list = vec![];
        assert!(has_strict_whitelist_domain(&btn));
        assert!(check_strict_whitelist_interlock(&btn, &[]).is_err());
        assert!(check_strict_whitelist_interlock(&btn, &["broadcasthe.net".to_string()]).is_err());

        // Non-BTN strict domain (passthepopcorn.me): approving a subdomain must NOT approve the parent.
        let mut ptp = sample_torrent(1);
        ptp.announce = Some("https://passthepopcorn.me./abc123/announce".to_string());
        ptp.announce_list = vec![vec![
            "https://passthepopcorn.me./abc123/announce".to_string()
        ]];
        assert!(has_strict_whitelist_domain(&ptp));
        assert!(check_strict_whitelist_interlock(&ptp, &[]).is_err());
        assert!(
            check_strict_whitelist_interlock(&ptp, &["please.passthepopcorn.me".to_string()])
                .is_err()
        );
        assert!(check_strict_whitelist_interlock(&ptp, &["passthepopcorn.me".to_string()]).is_ok());
        assert!(
            check_strict_whitelist_interlock(&ptp, &["passthepopcorn.me.".to_string()]).is_ok()
        );

        assert!(check_strict_whitelist_url("https://landof.tv./passkey/announce", &[]).is_err());
        assert!(check_strict_whitelist_url("udp://landof.tv.:1337/announce", &[]).is_err());
        assert!(check_strict_whitelist_url(
            "https://sub.passthepopcorn.me./announce",
            &["sub.passthepopcorn.me".into()]
        )
        .is_ok());
    }

    #[test]
    fn tracker_policy_enforces_blocked_trackers_trailing_dot_subdomains_and_whitelist_toggle() {
        let mut cfg = BtNativeConfig {
            blocked_trackers: vec!["Evil.Example.".into(), "sub.partial.org".into()],
            ..Default::default()
        };

        // Default strict whitelist is enabled by default.
        assert!(check_tracker_url_policy("https://landof.tv/announce", &cfg).is_err());

        // Blocked tracker enforced case-insensitively with trailing-dot and subdomain matching,
        // without leaking query passkeys in error output.
        for bad_url in [
            "https://evil.example/announce?passkey=TOPSECRET_PASSKEY",
            "https://EVIL.EXAMPLE./announce",
            "https://tracker.evil.example.:8443/0123456789abcdef0123456789abcdef/announce",
            "udp://sub.evil.example.:1337/announce",
            "https://deep.sub.partial.org/announce",
        ] {
            let err = check_tracker_url_policy(bad_url, &cfg).unwrap_err();
            let msg = err.to_string();
            assert!(matches!(err, MonarrError::Policy(_)));
            assert!(msg.contains("blocked_trackers"), "missing key in: {msg}");
            assert!(!msg.contains("TOPSECRET_PASSKEY"), "leaked passkey: {msg}");
            assert!(
                !msg.contains("0123456789abcdef"),
                "leaked path token: {msg}"
            );
        }

        // Unrelated domains and parent domain when only a subdomain is blocked must remain allowed.
        assert!(check_tracker_url_policy("https://notevil.example/announce", &cfg).is_ok());
        assert!(check_tracker_url_policy("https://partial.org/announce", &cfg).is_ok());

        // Approved private tracker exempts matching host/subdomain, not its unapproved parent.
        cfg.approved_private_trackers = vec!["tracker.evil.example".into()];
        assert!(check_tracker_url_policy("https://tracker.evil.example/announce", &cfg).is_ok());
        assert!(check_tracker_url_policy("https://evil.example/announce", &cfg).is_err());

        // Disabling default strict whitelist requires acknowledge_strict_whitelist_override=true
        // for non-BTN strict domains (passthepopcorn.me), while BTN remains immutably blocked.
        cfg.use_default_strict_whitelist = false;
        assert!(check_tracker_url_policy("https://landof.tv/announce", &cfg).is_err());
        assert!(check_tracker_url_policy("https://passthepopcorn.me/announce", &cfg).is_err());
        cfg.acknowledge_strict_whitelist_override = true;
        assert!(check_tracker_url_policy("https://landof.tv/announce", &cfg).is_err());
        assert!(check_tracker_url_policy("https://broadcasthe.net/announce", &cfg).is_err());
        assert!(check_tracker_url_policy("https://passthepopcorn.me/announce", &cfg).is_ok());
        cfg.blocked_trackers.push("passthepopcorn.me".into());
        assert!(
            check_tracker_url_policy("https://please.passthepopcorn.me./announce", &cfg).is_err()
        );

        // check_tracker_policy walks announce + announce_list tiers.
        let mut meta = sample_torrent(1);
        meta.announce = Some("https://good.example/announce".into());
        meta.announce_list = vec![
            vec!["https://good.example/announce".into()],
            vec!["https://cdn.evil.example./announce".into()],
        ];
        assert!(check_tracker_policy(&meta, &cfg).is_err());
    }

    #[test]
    fn private_only_admission_rejects_public_torrents_with_actionable_error() {
        let pub_meta = sample_torrent(0);
        let priv_meta = sample_torrent(1);

        let permissive = BtNativeConfig::default();
        assert!(!permissive.require_private_torrents);
        assert!(check_private_only_admission(&pub_meta, &permissive).is_ok());
        assert!(check_private_only_admission(&priv_meta, &permissive).is_ok());

        let strict = BtNativeConfig {
            require_private_torrents: true,
            ..Default::default()
        };
        let err = check_private_only_admission(&pub_meta, &strict).unwrap_err();
        let msg = err.to_string();
        assert!(matches!(err, MonarrError::Policy(_)));
        assert!(msg.contains("private=1"), "expected actionable hint: {msg}");
        assert!(
            msg.contains("require_private_torrents = false"),
            "expected config hint: {msg}"
        );
        assert!(check_private_only_admission(&priv_meta, &strict).is_ok());
    }

    #[test]
    fn compiled_wire_identity_derives_immutable_ua_and_peer_id_prefix() {
        let (ua, prefix) =
            compiled_wire_identity().expect("crate version must derive valid wire identity");
        assert_eq!(ua, compiled_wire_user_agent());
        assert_eq!(prefix, compiled_peer_id_prefix().unwrap());
        assert_eq!(ua, format!("Monarr/{}", env!("CARGO_PKG_VERSION")));
        validate_honest_user_agent(&ua).unwrap();
        let generated_id = generate_honest_peer_id(&prefix).unwrap();
        assert!(generated_id.starts_with(prefix.as_bytes()));
        assert_eq!(
            ENGINE_WIRE_PEER_ID_PREFIX_BYTES
                .as_ref()
                .map(|b| b.as_slice()),
            Some(prefix.as_bytes())
        );

        for (ver, expected_ua, expected_prefix) in [
            ("0.1.0", "Monarr/0.1.0", "-MN0100-"),
            ("0.1.1", "Monarr/0.1.1", "-MN0101-"),
            ("0.2.0", "Monarr/0.2.0", "-MN0200-"),
            ("1.0.0", "Monarr/1.0.0", "-MN1000-"),
            ("9.9.99", "Monarr/9.9.99", "-MN9999-"),
        ] {
            let (derived_ua, derived_prefix) = derive_wire_identity_for_version(ver).unwrap();
            assert_eq!(derived_ua, expected_ua);
            assert_eq!(derived_prefix, expected_prefix);
            validate_honest_user_agent(&derived_ua).unwrap();
            assert!(generate_honest_peer_id(&derived_prefix)
                .unwrap()
                .starts_with(derived_prefix.as_bytes()));
        }

        for invalid in [
            "0.1.0-beta.1",
            "0.1.0-alpha",
            "0.1.0+build.1",
            "10.0.0",
            "0.10.0",
            "0.1.100",
            "0.1",
            "0.1.0.1",
            "01.0.0",
            "0.01.0",
            "0.1.00",
            "",
            " 0.1.0",
        ] {
            let err = derive_wire_identity_for_version(invalid).unwrap_err();
            assert!(
                matches!(err, MonarrError::Policy(_)),
                "expected Policy error for '{invalid}', got {err:?}"
            );
            assert!(parse_wire_peer_id_prefix_bytes(invalid).is_err());
        }
    }

    #[test]
    fn policy_rejects_unparseable_url_and_immutably_blocks_btn() {
        let mut cfg = BtNativeConfig {
            use_default_strict_whitelist: false,
            acknowledge_strict_whitelist_override: true,
            approved_private_trackers: vec![
                "broadcasthe.net".into(),
                "landof.tv".into(),
                "passthepopcorn.me".into(),
            ],
            ..Default::default()
        };

        // Fail closed on unparseable URL, missing host, or empty normalized host.
        for malformed in [
            "",
            "   ",
            "not-a-url",
            "udp:///announce",
            "mailto:ops@example.com",
            "https://.../announce",
        ] {
            let err_sw = check_strict_whitelist_url(malformed, &[]).unwrap_err();
            assert!(
                matches!(err_sw, MonarrError::Policy(_)),
                "check_strict_whitelist_url must fail closed on '{malformed}', got {err_sw:?}"
            );
            let err_pol = check_tracker_url_policy(malformed, &cfg).unwrap_err();
            assert!(
                matches!(err_pol, MonarrError::Policy(_)),
                "check_tracker_url_policy must fail closed on '{malformed}', got {err_pol:?}"
            );
        }

        // Immutable BTN domains stay blocked even when use_default_strict_whitelist=false,
        // acknowledge_strict_whitelist_override=true, AND listed in approved_private_trackers.
        for btn_url in [
            "https://broadcasthe.net/announce",
            "https://tracker.broadcasthe.net./announce",
            "https://landof.tv/announce",
            "udp://sub.landof.tv.:1337/announce",
        ] {
            assert!(matches!(
                check_strict_whitelist_url(btn_url, &cfg.approved_private_trackers),
                Err(MonarrError::Policy(_))
            ));
            assert!(matches!(
                check_tracker_url_policy(btn_url, &cfg),
                Err(MonarrError::Policy(_))
            ));
        }

        // Non-BTN strict domain (passthepopcorn.me) requires acknowledge_strict_whitelist_override=true.
        assert!(check_tracker_url_policy("https://passthepopcorn.me/announce", &cfg).is_ok());
        cfg.acknowledge_strict_whitelist_override = false;
        assert!(matches!(
            check_tracker_url_policy("https://passthepopcorn.me/announce", &cfg),
            Err(MonarrError::Policy(_))
        ));
    }

    #[test]
    fn authorized_private_immutably_refuses_btn_ptp_and_strict_whitelist_domains() {
        let swarm_id = [0x7Au8; 32];
        // Even with every possible config override enabled, AuthorizedPrivate MUST refuse BTN/PTP.
        let permissive_cfg = BtNativeConfig {
            use_default_strict_whitelist: false,
            acknowledge_strict_whitelist_override: true,
            approved_private_trackers: vec![
                "broadcasthe.net".into(),
                "landof.tv".into(),
                "passthepopcorn.me".into(),
            ],
            enable_dht_public: true,
            enable_pex_public: true,
            enable_lsd_public: true,
            enable_webseeds_public: true,
            ..Default::default()
        };

        for forbidden_url in [
            "https://broadcasthe.net/announce",
            "https://tracker.broadcasthe.net./announce",
            "https://landof.tv/passkey/announce",
            "udp://sub.landof.tv.:1337/announce",
            "https://passthepopcorn.me/announce",
            "https://please.passthepopcorn.me./xyz/announce",
            "monarr-swarm+https://broadcasthe.net/announce",
            "monarr-swarm+https://landof.tv/announce",
            "monarr-swarm+https://passthepopcorn.me/announce",
            // Percent-encoded, uppercase, trailing-dot, userinfo, and double-encoded variants
            // on non-special `monarr-swarm+https://` scheme must all fail closed.
            "monarr-swarm+https://tracker.broadcasthe%2enet/announce",
            "monarr-swarm+https://TRACKER.BROADCASTHE%2ENET.:8443/announce",
            "monarr-swarm+https://user:pass@landof%2etv./announce",
            "monarr-swarm+https://please.passthepopcorn%2EME./xyz/announce",
            "monarr-swarm+https://tracker.broadcasthe%252enet/announce",
            "monarr-swarm+https://tracker.landof%252etv/announce",
            "monarr-swarm+https://passthepopcorn%252eme/announce",
            "monarr-swarm+https://tracker.broadcasthe%2enet%2fevil/announce",
            "monarr-swarm+https://tracker.landof%2etv%5cevil/announce",
            "monarr-swarm+https://tracker.passthepopcorn%2eme%40evil.example/announce",
            "monarr-swarm+https://bad%ZZ.example/announce",
            "monarr-swarm+https://bad%2.example/announce",
            "monarr-swarm+https://tracker.broadcasthe.net\\@evil.example/announce",
            "monarr-swarm+https://tracker.broadcasthe%2enet?x=1",
        ] {
            assert!(
                matches!(
                    check_authorized_private_url(forbidden_url, &swarm_id),
                    Err(MonarrError::Policy(_))
                ),
                "expected Policy error for '{forbidden_url}'"
            );
            assert!(
                matches!(
                    check_strict_whitelist_url(forbidden_url, &[]),
                    Err(MonarrError::Policy(_))
                ),
                "check_strict_whitelist_url must block '{forbidden_url}'"
            );
            let mut meta = sample_torrent(1);
            meta.announce = Some(forbidden_url.into());
            meta.announce_list = vec![vec![forbidden_url.into()]];
            assert!(
                matches!(
                    SwarmPolicy::derive_for_mode(
                        &meta,
                        SwarmMode::AuthorizedPrivate { swarm_id },
                        &permissive_cfg,
                        false,
                    ),
                    Err(MonarrError::Policy(_))
                ),
                "derive_for_mode must reject '{forbidden_url}'"
            );
        }

        for ambiguous in [
            "monarr-swarm+https://landof.tv@safe.example/m",
            "monarr-swarm+https://safe.example\\@landof.tv/m",
        ] {
            assert!(check_authorized_private_url(ambiguous, &swarm_id).is_err());
        }

        // Reject zero swarm_id and non-private torrents.
        let mut ok_meta = sample_torrent(1);
        ok_meta.announce = Some("monarr-swarm+https://mirror.mycelium.example/announce".into());
        ok_meta.announce_list = vec![];
        assert!(
            SwarmPolicy::derive_authorized_private(&ok_meta, [0u8; 32], &permissive_cfg).is_err()
        );

        let pub_meta = sample_torrent(0);
        assert!(
            SwarmPolicy::derive_authorized_private(&pub_meta, swarm_id, &permissive_cfg).is_err()
        );

        let pol = SwarmPolicy::derive_authorized_private(&ok_meta, swarm_id, &permissive_cfg)
            .expect("valid private non-BTN/PTP swarm torrent must pass");
        assert!(pol.is_private);
        assert!(!pol.dht_enabled);
        assert!(!pol.pex_enabled);
        assert!(!pol.lsd_enabled);
        assert!(!pol.bep10_enabled);
        assert!(!pol.metadata_exchange_enabled);
        assert!(!pol.webseed_enabled);
        assert!(!pol.allow_fallback_trackers);
        assert_eq!(pol.mode, SwarmMode::AuthorizedPrivate { swarm_id });
    }
}
