pub mod arr;
pub mod config;
pub mod error;
pub mod events;
pub mod geoip;
pub mod irc_locator;
pub mod mediainfo;
pub mod passkey;
pub mod secret;
pub mod traits;
pub mod types;
pub mod vault;

pub use arr::*;
pub use config::{
    normalize_config_patch_module_aliases, warn_deprecated_toml_keys, CleanuperrConfig,
    CollectionsModuleConfig, CrossSeedConfig, DomainAutomationConfig, EncryptionMode,
    FeedsDomainConfig, GlobeConfig, GuardianConfig, HwAccelMode, IndexersProxyConfig,
    LiveTvModuleConfig, MonarrConfig, MutationPolicy, NotificationsModuleConfig, PlexConfig,
    PlexPathMapping, PolicySyncModuleConfig, PostProcessWorkerConfig, RequestsModuleConfig,
    RetentionModuleConfig, SubtitleProviderConfig, SubtitlesModuleConfig,
};
pub use error::{ModuleUnavailableReason, MonarrError, Result};
pub use events::{EventBus, MonarrEvent};
pub use geoip::{
    country_centroid, country_centroid_any, is_non_public_ip, GeoLocation, GeoPrecision,
    GeoResolver, GeoResolverInfo, MmdbMetadata, MmdbReader,
};
pub use irc_locator::{
    AnnounceDownloadResolver, IrcAnnounceLocator, IrcDownloadLocator, ResolvedTorrentBytes,
};
pub use mediainfo::{mediainfo_fingerprint, MediaAudioTrack, MediaInfoSummary, MediaSubtitleTrack};
pub use passkey::{
    canonical_passkey_slot, encode_torrent_bytes_base64, extract_announce_urls_from_torrent,
    extract_passkey_from_announce_url, extract_passkeys_from_torrent,
    extract_passkeys_from_torrent_base64, ExtractedPasskey, PasskeyLocation,
    MAX_TORRENT_EXTRACT_BYTES,
};
pub use secret::{redact_embedded_urls, redact_url_secrets, SecretString};
pub use traits::{
    ArrCatalogDomain, IndexerClient, LifecycleCoordinator, Module, PolicySyncProvider,
    PostImportProcessor, ResolvedDownloadSpec, TransferBackend,
};
pub use types::*;
pub use vault::{
    lookup_known_secret, mask_secret_hint, validate_secret_key, KnownSecretSpec,
    SecretCatalogEntry, SecretVault, KNOWN_SECRETS,
};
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
