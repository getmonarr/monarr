pub mod arr;
pub mod config;
pub mod edition;
pub mod error;
pub mod events;
pub mod geoip;
pub mod irc_locator;
pub mod mediainfo;
pub mod movie_owner;
pub mod net;
pub mod passkey;
pub mod policy;
pub mod process;
pub mod qbit;
pub mod queue_control;
pub mod reader_proof;
pub mod secret;
pub mod serde_util;
pub mod time;
pub mod traits;
pub mod types;
pub mod vault;
pub mod xml;

pub use arr::*;
pub use config::{
    normalize_config_patch_module_aliases, warn_deprecated_toml_keys, CleanuperrConfig,
    CollectionsModuleConfig, CrossSeedConfig, DomainAutomationConfig, EdgeAcmeConfig, EdgeAuthMode,
    EdgeAuthRule, EdgeCacheConfig, EdgeCapmailAuthConfig, EdgeConfig, EdgeHealthConfig,
    EdgeRateLimitConfig, EdgeTimeoutsConfig, EdgeTlsConfig, EdgeUpstreamRoute, FeedsDomainConfig,
    GlobeConfig, GuardianConfig, HwAccelMode, IndexersProxyConfig, LiveTvModuleConfig,
    MonarrConfig, MutationPolicy, NotificationsModuleConfig, PlexConfig, PlexPathMapping,
    PolicySyncModuleConfig, PostProcessWorkerConfig, QbittorrentMode, RequestsModuleConfig,
    RetentionModuleConfig, SubtitleProviderConfig, SubtitlesModuleConfig,
};
pub use edition::{movie_release_edition, normalize_movie_edition, parse_movie_edition};
pub use error::{ModuleUnavailableReason, MonarrError, Result};
pub use events::{EventBus, MonarrEvent};
pub use geoip::{
    country_centroid, country_centroid_any, GeoLocation, GeoPrecision, GeoResolver,
    GeoResolverInfo, MmdbMetadata, MmdbReader,
};
pub use irc_locator::{
    is_valid_irc_announce_id, is_valid_irc_info_hash, is_valid_irc_slug, is_valid_irc_torrent_id,
    is_valid_irc_tracker_host, AnnounceDownloadResolver, BtnTorrentIdResolver, IrcAnnounceLocator,
    IrcDownloadLocator, ResolvedTorrentBytes,
};
pub use mediainfo::{
    mediainfo_fingerprint, MediaAudioTrack, MediaInfoSummary, MediaSubtitleTrack,
    StorageResolution, STORAGE_POLICY_KEY,
};
pub use net::{
    canonicalize_ip, is_globally_routable_v4, is_globally_routable_v6, is_ip_blocked,
    is_link_local_or_metadata_ip, is_non_public_ip, is_restricted_hostname,
    parse_xff_right_to_left, resolve_client_ip, IpScopePolicy,
};
pub use passkey::{
    canonical_passkey_slot, encode_torrent_bytes_base64, extract_announce_urls_from_torrent,
    extract_passkey_from_announce_url, extract_passkeys_from_torrent,
    extract_passkeys_from_torrent_base64, ExtractedPasskey, PasskeyLocation,
    MAX_TORRENT_EXTRACT_BYTES,
};
pub use policy::{
    assert_safe_btn_download_url, host_matches_domain, is_btn_forbidden_group_unconditional,
    is_immutable_btn_tracker_domain, is_immutable_ptp_tracker_domain,
    is_strict_whitelist_tracker_domain, BTN_FORBIDDEN_GROUPS_UNCONDITIONAL,
    IMMUTABLE_BTN_TRACKER_DOMAINS, IMMUTABLE_PTP_TRACKER_DOMAINS, STRICT_WHITELIST_TRACKER_DOMAINS,
};
pub use qbit::*;
pub use queue_control::*;
pub use reader_proof::{ReaderValidationProof, VerifiedReaderPage};
pub use secret::{
    redact_audit_detail, redact_embedded_urls, redact_json_secrets, redact_text_secrets,
    redact_url_secrets, SecretString,
};
pub use serde_util::deserialize_double_option;
pub use time::{utc_days_ago, utc_days_from, utc_secs_ago, utc_secs_from};
pub use traits::{
    ArrCatalogDomain, ByteVerificationAdmission, ByteVerifyPermit, IndexerClient,
    LifecycleCoordinator, Module, PolicySyncProvider, PostImportProcessor, ResolvedDownloadSpec,
    TransferBackend,
};
pub use types::*;
pub use vault::{
    lookup_known_secret, mask_secret_hint, validate_secret_key, KnownSecretSpec,
    SecretCatalogEntry, SecretVault, KNOWN_SECRETS,
};
pub use xml::{escape_xml, strip_invalid_xml_chars};
pub use zeroize::Zeroizing;

/// Normalize an arbitrary incident identifier fragment into a stable lowercase hyphenated slug
/// shared across EventBus auto-triage and web telemetry.
pub fn normalize_incident_slug(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(64));
    let mut prev_dash = false;
    for ch in raw.chars() {
        if out.len() >= 64 {
            break;
        }
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    let trimmed = out.trim_matches('-').to_string();
    if trimmed.is_empty() {
        "unknown".to_string()
    } else {
        trimmed
    }
}

/// A stable number for clients that only know numeric ids.
pub fn deterministic_compat_id(raw: &str, offset: u64) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for &b in raw.as_bytes() {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    (hash % 1_000_000_000).saturating_add(offset).max(1)
}
