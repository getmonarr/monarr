//! Canonical Vault descriptor registry, live verification probes, and secret-free
//! last-test evidence. Never send saved values, provider payloads, or private
//! version tags to clients.
use super::*;
use ring::hmac;
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

const CHECKS_KEY: &str = "vault:checks:v1";
pub(super) const OS_KEY: &str = "media.opensubtitles_api_key";
pub(super) const OS_USER: &str = "media.opensubtitles_username";
pub(super) const OS_PASS: &str = "media.opensubtitles_password";
const SUBDL: &str = "media.subdl_api_key";
const CAPMAIL_TOKEN: &str = "email.capmail_provision_token";
const MUDDLEMAIL_TOKEN: &str = "email.muddlemail_provision_token";
const MAX_EVIDENCE_TEXT: usize = 280;
const MAX_ENDPOINT_PREVIEW: usize = 180;

/// Single-source-of-truth descriptor for every known Vault key and dynamic prefix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct VaultDescriptor<'a> {
    pub service: &'static str,
    pub category: &'static str,
    pub label: &'a str,
    /// Canonical verification classification: `"live"`, `"inbound_token"`, `"announce_key"`, or `"local"`.
    pub check_kind: &'static str,
    /// Legacy API field retained for additive compatibility: `"service"`, `"runtime"`, or `"local"`.
    pub legacy_test_kind: &'static str,
    /// Relative UI route where operators manage this integration.
    pub settings_route: &'static str,
    /// Human-readable auth scheme without exposing credentials.
    pub auth_scheme: &'static str,
    pub companion: Option<&'static str>,
    pub pair_id: Option<&'static str>,
    pub pair_label: Option<&'static str>,
    pub pair_role: Option<&'static str>,
    /// For announce passkeys, sibling live API key that can verify account access without HTML crawling.
    pub sibling_api_key: Option<&'static str>,
}

/// Structured, secret-free diagnostic receipt captured during credential probes.
#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub(super) struct ProbeEvidence {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status_code: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latency_ms: Option<u64>,
    pub summary: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recovery_hint: Option<String>,
    pub tested_at: String,
    pub endpoint_preview: String,
    pub auth_scheme: String,
}

pub(super) fn vault_descriptor<'a>(key: &str, custom_label: &'a str) -> VaultDescriptor<'a> {
    fn d<'a>(
        service: &'static str,
        category: &'static str,
        label: &'a str,
        check_kind: &'static str,
        settings_route: &'static str,
        auth_scheme: &'static str,
    ) -> VaultDescriptor<'a> {
        let legacy_test_kind = match check_kind {
            "live" => "service",
            "inbound_token" => "runtime",
            _ => "local",
        };
        VaultDescriptor {
            service,
            category,
            label,
            check_kind,
            legacy_test_kind,
            settings_route,
            auth_scheme,
            companion: None,
            pair_id: None,
            pair_label: None,
            pair_role: None,
            sibling_api_key: None,
        }
    }

    match key {
        OS_KEY => d(
            "OpenSubtitles",
            "Subtitles",
            "Application API key",
            "live",
            "settings/profiles?tab=subtitles",
            "Header: Api-Key",
        ),
        OS_USER => VaultDescriptor {
            companion: Some(OS_PASS),
            pair_id: Some("opensubtitles.account"),
            pair_label: Some("Account login"),
            pair_role: Some("primary"),
            ..d(
                "OpenSubtitles",
                "Subtitles",
                "Account username",
                "live",
                "settings/profiles?tab=subtitles",
                "REST Login (JWT)",
            )
        },
        OS_PASS => VaultDescriptor {
            companion: Some(OS_USER),
            pair_id: Some("opensubtitles.account"),
            pair_label: Some("Account login"),
            pair_role: Some("secondary"),
            ..d(
                "OpenSubtitles",
                "Subtitles",
                "Account password",
                "live",
                "settings/profiles?tab=subtitles",
                "REST Login (JWT)",
            )
        },
        SUBDL => d(
            "SubDL",
            "Subtitles",
            "API key",
            "live",
            "settings/profiles?tab=subtitles",
            "Query: api_key",
        ),
        "media.addic7ed_username" => VaultDescriptor {
            companion: Some("media.addic7ed_password"),
            pair_id: Some("addic7ed.account"),
            pair_label: Some("Account login"),
            pair_role: Some("primary"),
            ..d(
                "Addic7ed",
                "Subtitles",
                "Username",
                "local",
                "settings/profiles?tab=subtitles",
                "Form login",
            )
        },
        "media.addic7ed_password" => VaultDescriptor {
            companion: Some("media.addic7ed_username"),
            pair_id: Some("addic7ed.account"),
            pair_label: Some("Account login"),
            pair_role: Some("secondary"),
            ..d(
                "Addic7ed",
                "Subtitles",
                "Password",
                "local",
                "settings/profiles?tab=subtitles",
                "Form login",
            )
        },
        "media.podnapisi_username" => VaultDescriptor {
            companion: Some("media.podnapisi_password"),
            pair_id: Some("podnapisi.account"),
            pair_label: Some("Account login"),
            pair_role: Some("primary"),
            ..d(
                "Podnapisi",
                "Subtitles",
                "Username",
                "local",
                "settings/profiles?tab=subtitles",
                "Form login",
            )
        },
        "media.podnapisi_password" => VaultDescriptor {
            companion: Some("media.podnapisi_username"),
            pair_id: Some("podnapisi.account"),
            pair_label: Some("Account login"),
            pair_role: Some("secondary"),
            ..d(
                "Podnapisi",
                "Subtitles",
                "Password",
                "local",
                "settings/profiles?tab=subtitles",
                "Form login",
            )
        },
        "media.tmdb_api_key" => d(
            "TMDB",
            "Metadata",
            "API key",
            "live",
            "settings/setup",
            "Query: api_key (v3)",
        ),
        "media.tvdb_api_key" => d(
            "TheTVDB",
            "Metadata",
            "API key",
            "live",
            "settings/setup",
            "POST /v4/login",
        ),
        "plex.token" => d(
            "Plex",
            "Media server",
            "Server token",
            "live",
            "ops/plex",
            "Header: X-Plex-Token",
        ),
        "btn.api_key" => d(
            "BTN",
            "Indexers",
            "API key",
            "live",
            "settings/indexers",
            "JSON-RPC v1 API Key",
        ),
        "btn.passkey" => VaultDescriptor {
            sibling_api_key: Some("btn.api_key"),
            ..d(
                "BTN",
                "Indexers",
                "Tracker passkey",
                "announce_key",
                "settings/indexers",
                "Announce URL passkey",
            )
        },
        "ptp.passkey" => VaultDescriptor {
            sibling_api_key: Some("ptp.api_key"),
            ..d(
                "PassThePopcorn",
                "Indexers",
                "Tracker passkey",
                "announce_key",
                "settings/indexers",
                "Announce URL passkey",
            )
        },
        "ptp.api_user" => VaultDescriptor {
            companion: Some("ptp.api_key"),
            pair_id: Some("ptp.api"),
            pair_label: Some("API credentials"),
            pair_role: Some("primary"),
            ..d(
                "PassThePopcorn",
                "Indexers",
                "API user",
                "live",
                "settings/indexers",
                "Header: ApiUser / ApiKey",
            )
        },
        "ptp.api_key" => VaultDescriptor {
            companion: Some("ptp.api_user"),
            pair_id: Some("ptp.api"),
            pair_label: Some("API credentials"),
            pair_role: Some("secondary"),
            ..d(
                "PassThePopcorn",
                "Indexers",
                "API key",
                "live",
                "settings/indexers",
                "Header: ApiUser / ApiKey",
            )
        },
        "bhd.api_key" => d(
            "BeyondHD",
            "Indexers",
            "API key",
            "live",
            "settings/indexers",
            "Path API Key (JSON)",
        ),
        "bhd.rss_key" => VaultDescriptor {
            sibling_api_key: Some("bhd.api_key"),
            ..d(
                "BeyondHD",
                "Indexers",
                "RSS key",
                "announce_key",
                "settings/indexers",
                "RSS download key",
            )
        },
        "bhd.passkey" => VaultDescriptor {
            sibling_api_key: Some("bhd.api_key"),
            ..d(
                "BeyondHD",
                "Indexers",
                "Tracker passkey",
                "announce_key",
                "settings/indexers",
                "Announce URL passkey",
            )
        },
        "blu.passkey" => d(
            "Blutopia",
            "Indexers",
            "Tracker passkey",
            "announce_key",
            "settings/indexers",
            "Announce URL passkey",
        ),
        "aither.passkey" => d(
            "Aither",
            "Indexers",
            "Tracker passkey",
            "announce_key",
            "settings/indexers",
            "Announce URL passkey",
        ),
        "red.passkey" => d(
            "Redacted",
            "Indexers",
            "Tracker passkey",
            "announce_key",
            "settings/indexers",
            "Announce URL passkey",
        ),
        "ops.passkey" => d(
            "Orpheus",
            "Indexers",
            "Tracker passkey",
            "announce_key",
            "settings/indexers",
            "Announce URL passkey",
        ),
        "mtv.passkey" => d(
            "MoreThanTV",
            "Indexers",
            "Tracker passkey",
            "announce_key",
            "settings/indexers",
            "Announce URL passkey",
        ),
        "tl.passkey" => d(
            "TorrentLeech",
            "Indexers",
            "Tracker passkey",
            "announce_key",
            "settings/indexers",
            "Announce URL passkey",
        ),
        "ipt.passkey" => d(
            "IPTorrents",
            "Indexers",
            "Tracker passkey",
            "announce_key",
            "settings/indexers",
            "Announce URL passkey",
        ),
        "ant.passkey" => d(
            "Anthelion",
            "Indexers",
            "Tracker passkey",
            "announce_key",
            "settings/indexers",
            "Announce URL passkey",
        ),
        "ggn.passkey" => d(
            "GazelleGames",
            "Indexers",
            "Tracker passkey",
            "announce_key",
            "settings/indexers",
            "Announce URL passkey",
        ),
        "mam.passkey" => d(
            "MyAnonamouse",
            "Indexers",
            "Tracker passkey",
            "announce_key",
            "settings/indexers",
            "Announce URL passkey",
        ),
        "hdbits.username" => VaultDescriptor {
            companion: Some("hdbits.passkey"),
            pair_id: Some("hdbits.api"),
            pair_label: Some("API login"),
            pair_role: Some("primary"),
            ..d(
                "HDBits",
                "Indexers",
                "Username",
                "live",
                "settings/indexers",
                "JSON body: username + passkey",
            )
        },
        "hdbits.passkey" => VaultDescriptor {
            companion: Some("hdbits.username"),
            pair_id: Some("hdbits.api"),
            pair_label: Some("API login"),
            pair_role: Some("secondary"),
            ..d(
                "HDBits",
                "Indexers",
                "Passkey",
                "live",
                "settings/indexers",
                "JSON body: username + passkey",
            )
        },
        "filelist.username" => VaultDescriptor {
            companion: Some("filelist.passkey"),
            pair_id: Some("filelist.api"),
            pair_label: Some("API login"),
            pair_role: Some("primary"),
            ..d(
                "FileList",
                "Indexers",
                "Username",
                "live",
                "settings/indexers",
                "Query: username + passkey",
            )
        },
        "filelist.passkey" => VaultDescriptor {
            companion: Some("filelist.username"),
            pair_id: Some("filelist.api"),
            pair_label: Some("API login"),
            pair_role: Some("secondary"),
            ..d(
                "FileList",
                "Indexers",
                "Passkey",
                "live",
                "settings/indexers",
                "Query: username + passkey",
            )
        },
        k if is_retired_prowlarr_key(k) => d(
            "Prowlarr (Retired)",
            "Legacy",
            "Retired API key",
            "local",
            "settings/vault",
            "Retired slot (unused)",
        ),
        "swarm.node_ed25519_pkcs8"
        | "swarm.billing_token"
        | "swarm.capmail_token"
        | "swarm.voucher_blinding_seed"
        | "swarm.renewal_source"
        | "swarm.standing_lease"
        | "swarm.epoch_psk" => d(
            "Monarr Mycelium",
            "Private swarm",
            monarr_core::vault::lookup_known_secret(key).map_or(custom_label, |spec| spec.label),
            "local",
            "settings/vault",
            match key {
                "swarm.node_ed25519_pkcs8" => "Ed25519 signing key",
                "swarm.billing_token" => "Scoped billing mailbox token",
                "swarm.capmail_token" => "CAPMail mailbox token",
                "swarm.renewal_source" => "Witness renewal service",
                "swarm.standing_lease" => "Standing lease (scap1)",
                "swarm.epoch_psk" => "Operational epoch PSK",
                _ => "Local voucher blinding seed",
            },
        ),
        "policy.github_token" => d(
            "GitHub",
            "Policy sync",
            "Access token",
            "live",
            "settings/profiles",
            "Authorization: Bearer",
        ),
        "qbit.password" => d(
            "qBittorrent",
            "Downloads",
            "Legacy password",
            "live",
            "settings/setup",
            "Form Cookie (/api/v2/auth/login)",
        ),
        "qbit.api_key" => d(
            "qBittorrent",
            "Downloads",
            "Legacy API key",
            "live",
            "settings/setup",
            "Authorization: Bearer",
        ),
        "clients.qbittorrent.password" => d(
            "qBittorrent",
            "Downloads",
            "Web UI password",
            "live",
            "settings/setup",
            "Form Cookie (/api/v2/auth/login)",
        ),
        "clients.qbittorrent.api_key" => d(
            "qBittorrent",
            "Downloads",
            "API key",
            "live",
            "settings/setup",
            "Authorization: Bearer",
        ),
        "usenet.primary.password" => d(
            "Usenet",
            "Downloads",
            "Provider password",
            "live",
            "settings/setup",
            "NNTP AUTHINFO",
        ),
        "web.usenet_compat.api_key" => d(
            "Usenet",
            "Downloads",
            "Queue API key",
            "inbound_token",
            "settings/system",
            "Header: X-Api-Key / apikey",
        ),
        "web.auth_token" => d(
            "Monarr",
            "Access",
            "Web and API token",
            "inbound_token",
            "settings/system",
            "Authorization: Bearer",
        ),
        "mcp.auth_token" => d(
            "Monarr",
            "Access",
            "MCP token",
            "inbound_token",
            "settings/system",
            "Authorization: Bearer",
        ),
        "web.seerr_compat_api_key" => d(
            "Seerr",
            "Requests",
            "API key",
            "inbound_token",
            "settings/system",
            "Header: X-Api-Key",
        ),
        "web.sonarr_compat_api_key" => d(
            "Monarr",
            "Access",
            "TV compat API key",
            "inbound_token",
            "settings/system",
            "Header: X-Api-Key",
        ),
        "web.radarr_compat_api_key" => d(
            "Monarr",
            "Access",
            "Movie compat API key",
            "inbound_token",
            "settings/system",
            "Header: X-Api-Key",
        ),
        "web.lidarr_compat_api_key" => d(
            "Monarr",
            "Access",
            "Music compat API key",
            "inbound_token",
            "settings/system",
            "Header: X-Api-Key",
        ),
        "web.torznab_api_key" => d(
            "Monarr",
            "Access",
            custom_label,
            "inbound_token",
            "settings/system",
            "Query: apikey",
        ),
        "email.password" => d(
            "Email",
            "Notifications",
            "Mailbox password",
            "live",
            "settings/notifications",
            "SMTP / IMAP AUTH",
        ),
        CAPMAIL_TOKEN | MUDDLEMAIL_TOKEN => d(
            "Email",
            "Notifications",
            "CapMail provisioning token",
            "live",
            "settings/notifications",
            "Bearer (CapMail MCP)",
        ),
        "irc.nickserv_password" => d(
            "IRC",
            "Announcements",
            "NickServ password",
            "live",
            "ops/automation?tab=irc",
            "IRC NickServ IDENTIFY",
        ),
        "racer.irc_bridge.password" => d(
            "IRC",
            "Announcements",
            "Bridge password",
            "live",
            "ops/automation?tab=irc",
            "IMAP / SMTP AUTH",
        ),
        k if k.starts_with("clients.qbittorrent.") => {
            let live = k.ends_with(".password") || k.ends_with(".api_key");
            d(
                "qBittorrent",
                "Downloads",
                custom_label,
                if live { "live" } else { "local" },
                "settings/setup",
                if k.ends_with(".api_key") {
                    "Authorization: Bearer"
                } else {
                    "Form Cookie (/api/v2/auth/login)"
                },
            )
        }
        k if k.starts_with("clients.transmission.") => d(
            "Transmission",
            "Downloads",
            custom_label,
            if k.ends_with(".password") {
                "live"
            } else {
                "local"
            },
            "settings/setup",
            "HTTP Basic + X-Transmission-Session-Id",
        ),
        k if k.starts_with("clients.nzbget.") => d(
            "NZBGet",
            "Downloads",
            custom_label,
            "local",
            "settings/setup",
            "NZBGet ControlPassword",
        ),
        k if k.starts_with("youtube.oauth.") => d(
            "YouTube",
            "Sources",
            "OAuth tokens",
            "local",
            "library/youtube",
            "OAuth 2.0 tokens",
        ),
        k if k.starts_with("irc.") => d(
            "IRC",
            "Announcements",
            custom_label,
            "live",
            "ops/automation?tab=irc",
            "IRC NickServ / SASL",
        ),
        k if k.starts_with("racer.") => d(
            "IRC",
            "Announcements",
            custom_label,
            "local",
            "ops/automation?tab=irc",
            "IRC bridge credential",
        ),
        k if k.starts_with("livetv.source.") => d(
            "Live TV",
            "Sources",
            custom_label,
            "live",
            "ops/livetv",
            "Xtream / M3U Auth",
        ),
        k if k.starts_with("livetv.") => d(
            "Live TV",
            "Sources",
            custom_label,
            "local",
            "ops/livetv",
            "Live TV credential",
        ),
        k if k.starts_with("usenet.archive.") => d(
            "Usenet archives",
            "Downloads",
            "ZIP password",
            "local",
            "settings/setup",
            "WinZip AES password",
        ),
        k if k.starts_with("usenet.") => d(
            "Usenet",
            "Downloads",
            custom_label,
            "local",
            "settings/setup",
            "NNTP credential",
        ),
        k if k.starts_with("email.") => d(
            "Email",
            "Notifications",
            custom_label,
            "local",
            "settings/notifications",
            "Email credential",
        ),
        k if k.starts_with("notif.")
            || k.starts_with("notifications.")
            || k.starts_with("notifiarr.") =>
        {
            d(
                "Notifications",
                "Notifications",
                custom_label,
                "local",
                "settings/notifications",
                "Webhook / notification key",
            )
        }
        k if k.starts_with("native_idx.") => d(
            "Indexers",
            "Indexers",
            custom_label,
            if k.ends_with(".passkey") {
                "announce_key"
            } else {
                "local"
            },
            "settings/indexers",
            if k.ends_with(".passkey") {
                "Announce URL passkey"
            } else {
                "Indexer credential"
            },
        ),
        k if k.starts_with("indexer.") => d(
            "Other indexers",
            "Indexers",
            custom_label,
            if k.ends_with(".passkey") {
                "announce_key"
            } else {
                "local"
            },
            "settings/indexers",
            if k.ends_with(".passkey") {
                "Announce URL passkey"
            } else {
                "Indexer credential"
            },
        ),
        k if k.ends_with(".passkey") => d(
            "Other indexers",
            "Indexers",
            custom_label,
            "announce_key",
            "settings/indexers",
            "Announce URL passkey",
        ),
        _ => d(
            "Other credentials",
            "Custom",
            custom_label,
            "local",
            "settings/vault",
            "Encrypted Vault slot",
        ),
    }
}

fn companion(key: &str) -> Option<&'static str> {
    vault_descriptor(key, "").companion
}

fn is_retired_prowlarr_key(key: &str) -> bool {
    key == "prowlarr.api_key" || key.starts_with("arr_sync.prowlarr.")
}

fn is_removable_entry(key: &str, updated_at: Option<&str>) -> bool {
    updated_at.is_some() && key != "artwork.hmac_secret" && key != "web.auth_token"
}

fn manage_mode(key: &str) -> &'static str {
    if is_retired_prowlarr_key(key) {
        "retired"
    } else if key.starts_with("youtube.oauth.") {
        "oauth_managed"
    } else if key == "plex.token" {
        "oauth_or_token"
    } else if key.ends_with(".passkey") {
        "passkey_import"
    } else if key.starts_with("livetv.source.")
        || key.starts_with("irc.")
        || key.starts_with("racer.")
        || key.starts_with("email.")
        || key.starts_with("clients.")
        || key.starts_with("indexer.")
        || key.starts_with("native_idx.")
        || key.starts_with("notif.")
        || key.starts_with("notifications.")
        || key.starts_with("notifiarr.")
    {
        "settings_managed"
    } else {
        "vault_direct"
    }
}

fn manage_route(key: &str) -> &'static str {
    if is_retired_prowlarr_key(key) {
        "/settings/vault"
    } else if key.starts_with("youtube.oauth.") {
        "/library/youtube"
    } else if key == "plex.token" {
        "/ops/plex"
    } else if key.starts_with("livetv.") {
        "/ops/livetv"
    } else if key.starts_with("irc.") || key.starts_with("racer.") {
        "/ops/automation"
    } else if key.ends_with(".passkey")
        || key.starts_with("btn.")
        || key.starts_with("ptp.")
        || key.starts_with("bhd.")
        || key.starts_with("hdbits.")
        || key.starts_with("filelist.")
        || key.starts_with("indexer.")
        || key.starts_with("native_idx.")
    {
        "/settings/indexers"
    } else if key.starts_with("media.") || key == "policy.github_token" {
        "/settings/profiles"
    } else if key.starts_with("email.")
        || key.starts_with("notif.")
        || key.starts_with("notifications.")
        || key.starts_with("notifiarr.")
    {
        "/settings/notifications"
    } else if key.starts_with("clients.") || key.starts_with("qbit.") || key.starts_with("usenet.")
    {
        "/settings/setup"
    } else if key.starts_with("web.") || key.starts_with("mcp.") {
        "/settings/system"
    } else {
        "/settings/vault"
    }
}

fn optional_detail<'a>(key: &str, description: &'a str) -> &'a str {
    match key {
        OS_KEY => "Add a free or paid application key. VIP membership is separate.",
        "bhd.rss_key" => "Only used for RSS downloads.",
        "policy.github_token" => "Raises the rate limit for guide updates.",
        "web.seerr_compat_api_key" => "Uses the web token unless you add a separate key.",
        _ if !description.trim().is_empty() => description,
        _ => "Optional credential slot.",
    }
}

fn check_kind(key: &str) -> &'static str {
    vault_descriptor(key, "").legacy_test_kind
}

#[cfg(any(test, feature = "bt-external"))]
pub(super) fn validate_probe_url(raw: &str, allow_private: bool) -> Result<url::Url> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(MonarrError::Parse("Endpoint URL is empty.".into()));
    }
    let policy = if allow_private {
        monarr_kernel::IpScopePolicy::AllowPrivateButBlockMetadata
    } else {
        monarr_kernel::IpScopePolicy::PublicOnly
    };
    let parsed = monarr_kernel::validate_http_url_with_policy(trimmed, policy)?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(MonarrError::Policy(
            "Endpoint URL must not embed credentials.".into(),
        ));
    }
    Ok(parsed)
}

pub(super) fn sanitize_endpoint_preview(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let lower = trimmed.to_ascii_lowercase();
    let cleaned = if lower.starts_with("http://") || lower.starts_with("https://") {
        let redacted = monarr_core::redact_url_secrets(trimmed);
        match url::Url::parse(&redacted) {
            Ok(u) if matches!(u.scheme(), "http" | "https") => {
                let host = u.host_str().unwrap_or("");
                let port = u.port().map(|p| format!(":{p}")).unwrap_or_default();
                let path = u.path();
                format!("{}://{host}{port}{path}", u.scheme())
            }
            _ => monarr_core::redact_text_secrets(trimmed),
        }
    } else {
        monarr_core::redact_text_secrets(trimmed)
    };
    truncate_chars(&cleaned, MAX_ENDPOINT_PREVIEW)
}

fn truncate_chars(raw: &str, max_chars: usize) -> String {
    if raw.chars().count() <= max_chars {
        raw.to_string()
    } else {
        let mut out: String = raw.chars().take(max_chars.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

fn scrub_text(raw: &str, secrets: &[&str], max_chars: usize) -> String {
    let mut cleaned = monarr_core::redact_text_secrets(raw);
    for secret in secrets {
        let s = secret.trim();
        if s.len() >= 4 {
            cleaned = cleaned.replace(s, "[REDACTED]");
        } else if !s.is_empty() && cleaned == s {
            cleaned = "[REDACTED]".to_string();
        }
    }
    truncate_chars(&cleaned, max_chars)
}

pub(super) fn redact_evidence(mut ev: ProbeEvidence, secrets: &[&str]) -> ProbeEvidence {
    ev.summary = scrub_text(&ev.summary, secrets, MAX_EVIDENCE_TEXT);
    ev.error = ev.error.map(|s| scrub_text(&s, secrets, MAX_EVIDENCE_TEXT));
    ev.recovery_hint = ev
        .recovery_hint
        .map(|s| scrub_text(&s, secrets, MAX_EVIDENCE_TEXT));
    ev.endpoint_preview = sanitize_endpoint_preview(&scrub_text(
        &ev.endpoint_preview,
        secrets,
        MAX_ENDPOINT_PREVIEW,
    ));
    ev
}

fn resolve_capmail_mcp_endpoint(cfg: &MonarrConfig) -> Option<String> {
    let raw = cfg
        .email
        .muddlemail_mcp_url
        .as_deref()
        .or(cfg.email.muddlemail_url.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let trimmed = raw.trim_end_matches('/');
    if trimmed.ends_with("/mcp") {
        Some(trimmed.to_string())
    } else {
        Some(format!("{trimmed}/mcp"))
    }
}

fn transmission_vault_target<'a>(
    cfg: &'a MonarrConfig,
    key: &str,
) -> Option<(
    &'static str,
    String,
    &'a monarr_core::config::TransmissionConfig,
)> {
    if key == "clients.transmission.password" {
        return cfg
            .clients
            .transmission
            .as_ref()
            .map(|c| ("transmission", "transmission".to_string(), c));
    }
    let id = monarr_core::config::NamedTransmissionConfig::parse_vault_password_key(key)?;
    cfg.clients
        .transmission_instances
        .iter()
        .find(|inst| inst.id.eq_ignore_ascii_case(&id))
        .map(|inst| ("named", inst.id.clone(), &inst.config))
}

fn primary_usenet_server(cfg: &MonarrConfig) -> Option<&monarr_core::config::NntpServerConfig> {
    cfg.usenet.servers.iter().min_by_key(|s| s.priority)
}

fn endpoint_preview_for(cfg: &MonarrConfig, key: &str) -> String {
    let raw = match key {
        OS_KEY | OS_USER | OS_PASS => "https://api.opensubtitles.com/api/v1".to_string(),
        SUBDL => "https://api.subdl.com/api/v1/subtitles".to_string(),
        "media.tmdb_api_key" => cfg
            .media
            .tmdb_base_url
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("https://api.themoviedb.org/3")
            .to_string(),
        "media.tvdb_api_key" => "https://api4.thetvdb.com/v4/login".to_string(),
        "policy.github_token" => "https://api.github.com/user".to_string(),
        "plex.token" => cfg
            .effective_plex_config()
            .url
            .as_deref()
            .unwrap_or("Plex server (not configured)")
            .to_string(),
        "btn.api_key" => "https://api.broadcasthe.net".to_string(),
        "ptp.api_user" | "ptp.api_key" => "https://passthepopcorn.me/torrents.php".to_string(),
        "hdbits.username" | "hdbits.passkey" => "https://hdbits.org/api/torrents".to_string(),
        "bhd.api_key" => "https://beyond-hd.me/api/torrents/{key}".to_string(),
        "filelist.username" | "filelist.passkey" => "https://filelist.io/api.php".to_string(),
        k if is_retired_prowlarr_key(k) => "Retired — native indexers used instead".to_string(),
        k if k.starts_with("clients.qbittorrent.") || k.starts_with("qbit.") => {
            qbit_vault_target(cfg, k)
                .map(|q| format!("{}/api/v2/app/version", q.url.trim_end_matches('/')))
                .unwrap_or_else(|| "qBittorrent (not configured)".to_string())
        }
        k if k.starts_with("clients.transmission.") => transmission_vault_target(cfg, k)
            .map(|(_, _, t)| t.url.clone())
            .unwrap_or_else(|| "Transmission (not configured)".to_string()),
        "usenet.primary.password" => primary_usenet_server(cfg)
            .map(|s| {
                format!(
                    "{}:{} ({})",
                    s.host,
                    s.port,
                    if s.use_tls { "NNTPS/TLS" } else { "NNTP" }
                )
            })
            .unwrap_or_else(|| "Usenet server (not configured)".to_string()),
        CAPMAIL_TOKEN | MUDDLEMAIL_TOKEN => resolve_capmail_mcp_endpoint(cfg)
            .unwrap_or_else(|| "CapMail MCP URL (not configured)".to_string()),
        "email.password" => {
            let smtp = cfg.email.smtp_host.as_deref().filter(|s| !s.is_empty());
            let imap = cfg.email.imap_host.as_deref().filter(|s| !s.is_empty());
            match (smtp, imap) {
                (Some(s), Some(i)) => format!(
                    "SMTP {s}:{} / IMAP {i}:{}",
                    cfg.email.smtp_port, cfg.email.imap_port
                ),
                (Some(s), None) => format!("SMTP {s}:{}", cfg.email.smtp_port),
                (None, Some(i)) => format!("IMAP {i}:{}", cfg.email.imap_port),
                (None, None) => "SMTP/IMAP (not configured)".to_string(),
            }
        }
        "racer.irc_bridge.password" => {
            let imap = cfg
                .racer
                .irc_bridge
                .imap_host
                .as_deref()
                .filter(|s| !s.is_empty());
            match imap {
                Some(h) => format!("IMAP {h}:{}", cfg.racer.irc_bridge.imap_port),
                None => "IRC Email Bridge (not configured)".to_string(),
            }
        }
        k if k.starts_with("irc.") => cfg
            .racer
            .irc_networks
            .first()
            .map(|n| format!("{}:{}", n.server, n.port))
            .unwrap_or_else(|| "IRC network (not configured)".to_string()),
        k if k.starts_with("livetv.source.") => {
            format!("Live TV source {}", &k["livetv.source.".len()..])
        }
        "web.auth_token" => "Monarr HTTP · /api/v1/*".to_string(),
        "mcp.auth_token" => "Monarr HTTP · /mcp".to_string(),
        "web.seerr_compat_api_key" => "Monarr HTTP · /seerr/api/v1/*".to_string(),
        "web.usenet_compat.api_key" => "Monarr HTTP · SABnzbd/NZBGet compat".to_string(),
        "web.sonarr_compat_api_key" => "Monarr HTTP · /api/v3/* (TV)".to_string(),
        "web.radarr_compat_api_key" => "Monarr HTTP · /api/v3/* (Movies)".to_string(),
        "web.lidarr_compat_api_key" => "Monarr HTTP · /api/v1/* (Music)".to_string(),
        k if vault_descriptor(k, "").check_kind == "announce_key" => {
            "Tracker announce URL (no HTTP probe)".to_string()
        }
        _ => "Encrypted Vault slot".to_string(),
    };
    sanitize_endpoint_preview(&raw)
}

fn recovery_hint_for(key: &str, desc: &VaultDescriptor<'_>) -> Option<String> {
    if desc.check_kind == "announce_key" {
        return desc.sibling_api_key.map(|sib| {
            format!("Announce passkeys are never probed via HTML. Test account access via {sib}.")
        });
    }
    if desc.check_kind == "inbound_token" {
        return Some(format!(
            "Pass this token to Monarr via {} on {}.",
            desc.auth_scheme, desc.settings_route
        ));
    }
    match key {
        "btn.api_key" => Some("Approve this server's static IP and API key in BTN User Settings.".into()),
        CAPMAIL_TOKEN | MUDDLEMAIL_TOKEN => {
            Some("Check CapMail MCP URL and provisioning token in Settings → Notifications.".into())
        }
        "email.password" => {
            Some("Verify SMTP/IMAP host, port, TLS mode, and mailbox password in Settings → Notifications.".into())
        }
        "racer.irc_bridge.password" => {
            Some("Verify IRC Email Bridge IMAP/SMTP host and password in Ops → Automation → IRC.".into())
        }
        k if k.starts_with("irc.") => {
            Some("Check IRC network connection and NickServ credentials in Ops → Automation → IRC.".into())
        }
        k if k.starts_with("livetv.source.") => {
            Some("Inspect provider URL, account expiry, and active connections in Ops → Live TV.".into())
        }
        k if k.starts_with("clients.transmission.") => {
            Some("Check Transmission RPC URL, username, password, and IP whitelist in Setup.".into())
        }
        "usenet.primary.password" => {
            Some("Check NNTP host, port, TLS mode, username, and password in Setup.".into())
        }
        _ => None,
    }
}

// Include related credentials and the authentication target. Config-only secrets
// have no updated_at, so bind them with a domain-separated MAC, never a plaintext
// value, public digest or last-four hint. No decryption during catalog reads.
fn version(
    vault: &SecretVault,
    cfg: &MonarrConfig,
    revisions: &HashMap<String, String>,
    key: &str,
) -> String {
    let material = vault.derive_subkey(b"monarr.vault.check.v1");
    let signing = hmac::Key::new(hmac::HMAC_SHA256, material.as_ref());
    let mut ctx = hmac::Context::with_key(&signing);
    let mut add = |v: &str| {
        ctx.update(&(v.len() as u64).to_be_bytes());
        ctx.update(v.as_bytes());
    };
    let other = companion(key);
    for field in [
        Some(key),
        other,
        matches!(key, OS_USER | OS_PASS).then_some(OS_KEY),
    ]
    .into_iter()
    .flatten()
    {
        add(field);
        add(revisions.get(field).map(String::as_str).unwrap_or(""));
        if !revisions.contains_key(field) || check_kind(field) == "runtime" {
            add(runtime_secret_fallback(cfg, field).as_deref().unwrap_or(""));
        }
    }
    match key {
        "plex.token" => add(cfg.effective_plex_config().url.as_deref().unwrap_or("")),
        "media.tmdb_api_key" => add(cfg.media.tmdb_base_url.as_deref().unwrap_or("")),
        CAPMAIL_TOKEN | MUDDLEMAIL_TOKEN => {
            add(cfg.email.muddlemail_mcp_url.as_deref().unwrap_or(""));
            add(cfg.email.muddlemail_url.as_deref().unwrap_or(""));
        }
        "email.password" => {
            add(cfg.email.smtp_host.as_deref().unwrap_or(""));
            add(&cfg.email.smtp_port.to_string());
            add(cfg.email.imap_host.as_deref().unwrap_or(""));
            add(&cfg.email.imap_port.to_string());
        }
        "racer.irc_bridge.password" => {
            add(cfg.racer.irc_bridge.imap_host.as_deref().unwrap_or(""));
            add(&cfg.racer.irc_bridge.imap_port.to_string());
        }
        "usenet.primary.password" => {
            if let Some(s) = primary_usenet_server(cfg) {
                add(&s.host);
                add(&s.port.to_string());
                add(s.username.as_deref().unwrap_or(""));
            }
        }
        k if k.starts_with("clients.transmission.") => {
            if let Some((_, _, t)) = transmission_vault_target(cfg, k) {
                add(&t.url);
                add(t.username.as_deref().unwrap_or(""));
            }
        }
        _ => {
            if let Some(q) = qbit_vault_target(cfg, key) {
                add(&q.url);
                add(&q.username);
            }
        }
    }
    hex::encode(ctx.sign().as_ref())
}

// Membership belongs to the account, API access to the consumer key. Only
// retain typed evidence from successful checks, never a profile or login payload.
fn opensubtitles_evidence(slot: &str, source: &Value, target: &mut Value) {
    match slot {
        OS_KEY => target["consumer_vip"] = json!(source["consumer_vip"].as_bool()),
        OS_USER | OS_PASS => {
            target["account_vip"] = json!(source["account_vip"].as_bool());
            target["allowed_downloads"] = json!(source["allowed_downloads"].as_u64());
        }
        _ => {}
    }
}

impl MonarrRuntime {
    async fn vault_revisions(&self) -> Result<HashMap<String, String>> {
        Ok(self
            .db
            .list_vault_secrets_meta()
            .await?
            .into_iter()
            .map(|m| (m.key, m.updated_at.to_rfc3339()))
            .collect())
    }

    async fn checks(&self) -> Result<tokio::sync::MutexGuard<'_, Option<Value>>> {
        let mut checks = self.vault_checks.lock().await;
        if checks.is_none() {
            let saved = self.db.get_kv(CHECKS_KEY).await?;
            *checks = Some(saved.filter(Value::is_object).unwrap_or_else(|| json!({})));
        }
        Ok(checks)
    }

    async fn load_secret_for_probe(&self, key: &str) -> Result<Option<SecretString>> {
        if let Some(s) = self.open_vault_secret_opt(key).await? {
            return Ok(Some(s));
        }
        let cfg = self.config.read().await;
        Ok(runtime_secret_fallback(&cfg, key).map(SecretString::new))
    }

    // A plan is an operator's annotation on one revision of the API key.
    // This action cannot replace credentials or assert that a test succeeded.
    pub(super) async fn set_opensubtitles_plan(&self, key: &str, req: &Value) -> Result<Value> {
        if key != OS_KEY
            || !matches!(req["api_plan"].as_str(), Some("unknown" | "free" | "paid"))
            || req
                .as_object()
                .is_none_or(|o| o.len() != 3 || !o.contains_key("updated_at"))
        {
            return Err(MonarrError::Parse(
                "Invalid OpenSubtitles API plan update.".into(),
            ));
        }
        self.ensure_mutations_allowed("set_api_plan").await?;
        let mut checks = self.checks().await?;
        let revisions = self.vault_revisions().await?;
        let cfg = self.config.read().await;
        if req["updated_at"] != json!(revisions.get(key))
            || (!revisions.contains_key(key) && runtime_secret_fallback(&cfg, key).is_none())
        {
            return Err(MonarrError::Policy(
                "Refresh the vault and select the current API key.".into(),
            ));
        }
        let revision = version(&self.vault, &cfg, &revisions, key);
        drop(cfg);
        let mut records = checks.as_ref().expect("initialized checks").clone();
        if records[key]["version"] != revision {
            records[key] = json!({"version":revision});
        }
        records[key]["api_plan"] = req["api_plan"].clone();
        self.db.set_kv(CHECKS_KEY, &records).await?;
        *checks = Some(records);
        Ok(json!({"key":key, "api_plan":req["api_plan"], "status":"plan_saved"}))
    }

    pub(super) async fn check_credential(&self, key: &str) -> Result<Value> {
        let revisions_before = self.vault_revisions().await?;
        let cfg_before = self.config.read().await.clone();
        let before = version(&self.vault, &cfg_before, &revisions_before, key);
        let desc = vault_descriptor(key, key);
        let endpoint = endpoint_preview_for(&cfg_before, key);

        let started = Instant::now();
        let result =
            tokio::time::timeout(Duration::from_secs(25), self.probe_credential(key)).await;
        let elapsed_ms = started.elapsed().as_millis().min(u64::MAX as u128) as u64;

        let mut answer = match result {
            Ok(Ok(v)) => v,
            Ok(Err(_)) => {
                json!({"ok":false,"error":"Could not complete credential probe. Check configuration and retry."})
            }
            Err(_) => {
                json!({"ok":false,"error":"Test timed out. Check connectivity and try again."})
            }
        };

        // Defense-in-depth scrubbing of saved secret values (never returned or persisted).
        let mut scrub_owned: Vec<SecretString> = Vec::new();
        for slot in [Some(key), desc.companion].into_iter().flatten() {
            if let Ok(Some(s)) = self.open_vault_secret_opt(slot).await {
                scrub_owned.push(s);
            }
            if let Some(fb) = runtime_secret_fallback(&cfg_before, slot) {
                scrub_owned.push(SecretString::new(fb));
            }
        }
        let scrub_refs: Vec<&str> = scrub_owned.iter().map(|s| s.expose_secret()).collect();

        // Missing login inputs prevent a probe. Never record a failed check
        // against the other, saved credential when no sign-in was attempted.
        if answer["missing_credential"].is_string() {
            answer["status"] = "untested".into();
            answer["status_detail"] = answer["error"].clone();
            return Ok(answer);
        }
        let ok = answer["ok"] == true;
        let status = if answer["not_needed"] == true {
            "not_needed"
        } else if !ok {
            "attention"
        } else if desc.legacy_test_kind == "local" {
            "local"
        } else {
            "verified"
        };
        let checked = chrono::Utc::now().to_rfc3339();
        let raw_summary =
            answer["message"]
                .as_str()
                .unwrap_or(if ok { "Check passed." } else { "" });
        let raw_error = if ok {
            None
        } else {
            answer["error"].as_str().map(ToOwned::to_owned)
        };
        let status_code = answer["status_code"]
            .as_u64()
            .and_then(|n| u16::try_from(n).ok());
        let latency_ms = answer["latency_ms"].as_u64().or(Some(elapsed_ms));
        let ep = answer["endpoint_preview"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or(&endpoint);
        let hint = if ok {
            None
        } else {
            answer["recovery_hint"]
                .as_str()
                .map(ToOwned::to_owned)
                .or_else(|| recovery_hint_for(key, &desc))
        };
        let evidence = redact_evidence(
            ProbeEvidence {
                status_code,
                latency_ms,
                summary: raw_summary.to_string(),
                error: raw_error,
                recovery_hint: hint,
                tested_at: checked.clone(),
                endpoint_preview: ep.to_string(),
                auth_scheme: desc.auth_scheme.to_string(),
            },
            &scrub_refs,
        );
        let evidence_json =
            serde_json::to_value(&evidence).map_err(|e| MonarrError::Internal(e.to_string()))?;
        let detail_text = if ok {
            evidence.summary.clone()
        } else {
            evidence
                .error
                .clone()
                .unwrap_or_else(|| "Test incomplete. Try again.".to_string())
        };
        answer["status"] = json!(status);
        answer["status_detail"] = json!(detail_text);
        answer["tested_at"] = json!(checked);
        answer["check_kind"] = json!(desc.check_kind);
        answer["endpoint_preview"] = json!(evidence.endpoint_preview);
        answer["auth_scheme"] = json!(evidence.auth_scheme);
        answer["latency_ms"] = json!(evidence.latency_ms);
        if let Some(code) = evidence.status_code {
            answer["status_code"] = json!(code);
        }
        answer["evidence"] = evidence_json.clone();
        if let Some(err) = evidence.error.as_deref() {
            answer["error"] = json!(err);
        }
        if !evidence.summary.is_empty() && ok {
            answer["message"] = json!(evidence.summary);
        }

        // Never hold a lock over network I/O. A late reply cannot verify a replacement.
        let mut checks = self.checks().await?;
        let revisions = self.vault_revisions().await?;
        let cfg = self.config.read().await.clone();
        if before != version(&self.vault, &cfg, &revisions, key) {
            return Ok(
                json!({"ok":false,"status":"untested","error":"Credential changed during the test. Test the new value."}),
            );
        }
        let records = checks.as_mut().expect("initialized checks");
        records
            .as_object_mut()
            .expect("check map")
            .retain(|k, _| revisions.contains_key(k) || lookup_known_secret(k).is_some());
        for slot in [Some(key), desc.companion].into_iter().flatten() {
            if !revisions.contains_key(slot) && runtime_secret_fallback(&cfg, slot).is_none() {
                continue;
            }
            let revision = version(&self.vault, &cfg, &revisions, slot);
            let mut receipt = json!({
                "version": revision,
                "status": status,
                "detail": detail_text,
                "tested_at": checked,
                "evidence": evidence_json,
            });
            if slot == OS_KEY && records[slot]["version"] == revision {
                receipt["api_plan"] = records[slot]["api_plan"].clone();
            }
            if status == "verified" {
                opensubtitles_evidence(slot, &answer, &mut receipt);
            }
            records[slot] = receipt;
        }
        // In a locked or shadow runtime the result belongs to this process only.
        if let Ok(_gate) = self.try_acquire_transition_read_gate("vault_check") {
            if self.ensure_mutations_allowed("vault_check").await.is_ok() {
                self.db.set_kv(CHECKS_KEY, records).await?;
            }
        }
        Ok(answer)
    }

    async fn probe_credential(&self, key: &str) -> Result<Value> {
        let desc = vault_descriptor(key, key);
        match key {
            k if is_retired_prowlarr_key(k) => Ok(json!({
                "ok": false,
                "not_needed": true,
                "message": "Monarr replaces Prowlarr natively. You can safely remove this retired key.",
            })),
            OS_KEY | OS_USER | OS_PASS | SUBDL => self.verify_subtitle_credential(key).await,
            "media.tvdb_api_key" | "policy.github_token" => self.test_api_token(key).await,
            CAPMAIL_TOKEN | MUDDLEMAIL_TOKEN => self.probe_capmail_token(key).await,
            "email.password" => self.probe_email_password().await,
            "racer.irc_bridge.password" => self.probe_irc_bridge_password().await,
            k if k.starts_with("irc.") => self.probe_irc_network(k).await,
            k if k.starts_with("livetv.source.") => self.probe_livetv_source(k).await,
            k if k.starts_with("clients.transmission.") && k.ends_with(".password") => {
                self.probe_transmission_password(k).await
            }
            "usenet.primary.password" => self.probe_usenet_primary().await,
            _ if desc.check_kind == "live" => self.verify_vault_secret_live(key).await,
            _ => {
                let stored = self.db.get_vault_secret_blob(key).await?;
                let active =
                    runtime_secret_fallback(&*self.config.read().await, key).map(SecretString::new);
                let value = match stored {
                    Some(b) => self.vault.open(key, &b.ciphertext, &b.nonce)?,
                    None => match active.clone() {
                        Some(v) => v,
                        None => {
                            return Ok(
                                json!({"ok":false,"error":"Save a credential before testing."}),
                            )
                        }
                    },
                };
                let raw = value.expose_secret();
                let archive = monarr_core::is_usenet_archive_slot(key);
                if raw.is_empty()
                    || (archive && raw.len() > 1024)
                    || (!archive
                        && (raw.trim().is_empty()
                            || raw == "[REDACTED]"
                            || raw.starts_with("${secret:")))
                {
                    return Ok(
                        json!({"ok":false,"error":"Replace the empty or unresolved value."}),
                    );
                }
                if desc.check_kind == "inbound_token" {
                    return Ok(if active.as_ref() == Some(&value) {
                        json!({"ok":true,"message":"Matches the active Monarr inbound access key."})
                    } else {
                        json!({"ok":false,"error":"The saved value is not active. Check the configuration reference and restart Monarr."})
                    });
                }
                if desc.check_kind == "announce_key" || key.ends_with(".rss_key") {
                    if raw.chars().any(char::is_whitespace) {
                        return Ok(
                            json!({"ok":false,"error":"Remove spaces or line breaks and save again."}),
                        );
                    }
                    // Strictly zero HTTP requests for announce passkeys (never crawl BTN HTML).
                    let msg = match desc.sibling_api_key {
                        Some(sib) => format!(
                            "Announce passkey format valid. No tracker HTTP request sent; test account access via {sib}."
                        ),
                        None => "Announce passkey format valid. No tracker HTTP request sent.".into(),
                    };
                    return Ok(json!({"ok":true,"message":msg}));
                }
                Ok(json!({
                    "ok": true,
                    "message": if archive {
                        "Password decrypted. Resume the transfer to test the ZIP file."
                    } else {
                        "Encrypted value readable. No provider sign-in was attempted."
                    }
                }))
            }
        }
    }

    async fn probe_capmail_token(&self, key: &str) -> Result<Value> {
        let Some(token) = self.load_secret_for_probe(key).await? else {
            return Ok(json!({"ok":false,"error":"Save a CapMail provisioning token first."}));
        };
        let cfg = self.config.read().await.clone();
        let mut probe_cfg =
            crate::email::load_email_config_from_db_with_vault(&self.db, &self.vault)
                .await
                .ok()
                .flatten()
                .unwrap_or_else(|| cfg.email.clone());
        probe_cfg.muddlemail_provision_token = Some(token);
        let res = crate::email::probe_capmail_mcp(&probe_cfg).await?;
        let ok = res["ok"].as_bool().unwrap_or(false);
        let mut out = json!({
            "ok": ok,
            "endpoint_preview": res["endpoint"].as_str().unwrap_or_default(),
            "latency_ms": res["latency_ms"],
        });
        if let Some(code) = res["http_status"].as_u64() {
            out["status_code"] = json!(code);
        }
        if ok {
            let msg = res["message"]
                .as_str()
                .filter(|s| !s.is_empty())
                .unwrap_or("CapMail MCP list_domains OK.");
            out["message"] = json!(msg);
        } else {
            let err = res["message"]
                .as_str()
                .or_else(|| res["error"].as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("CapMail MCP probe failed.");
            out["error"] = json!(err);
            if res["error"].as_str() == Some("capmail_url is not configured") {
                out["recovery_hint"] =
                    json!("Set the CapMail server URL in Settings → Notifications.");
            } else if res["http_status"].as_u64() == Some(404) {
                out["recovery_hint"] = json!(
                    "Verify the CapMail server URL (including /mcp path) in Settings → Notifications."
                );
            }
        }
        Ok(out)
    }

    async fn probe_email_password(&self) -> Result<Value> {
        let Some(password) = self.load_secret_for_probe("email.password").await? else {
            return Ok(json!({"ok":false,"error":"Save an email mailbox password first."}));
        };
        let cfg = self.config.read().await.clone();
        let mut probe_cfg =
            crate::email::load_email_config_from_db_with_vault(&self.db, &self.vault)
                .await
                .ok()
                .flatten()
                .unwrap_or_else(|| cfg.email.clone());
        probe_cfg.password = Some(password);
        let res = crate::email::test_email_connection_live(&probe_cfg).await?;
        let ok = res["ok"].as_bool().unwrap_or(false);
        let mut out = json!({
            "ok": ok,
            "endpoint_preview": res["endpoint"].as_str().unwrap_or_default(),
            "latency_ms": res["latency_ms"],
        });
        if ok {
            let msg = res["message"]
                .as_str()
                .filter(|s| !s.is_empty())
                .unwrap_or("SMTP/IMAP authentication confirmed.");
            out["message"] = json!(msg);
        } else {
            let err = res["error"]
                .as_str()
                .or_else(|| res["message"].as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or(
                    "Could not verify email mailbox credentials. Check host, port, and TLS settings.",
                );
            out["error"] = json!(err);
        }
        Ok(out)
    }

    async fn probe_irc_bridge_password(&self) -> Result<Value> {
        let Some(password) = self
            .load_secret_for_probe("racer.irc_bridge.password")
            .await?
        else {
            return Ok(json!({"ok":false,"error":"Save an IRC bridge password first."}));
        };
        let cfg = self.config.read().await.clone();
        let mut bridge_cfg =
            crate::email::load_irc_bridge_config_from_db_with_vault(&self.db, &self.vault)
                .await
                .ok()
                .flatten()
                .unwrap_or_else(|| cfg.racer.irc_bridge.clone());
        bridge_cfg.password = Some(password);
        if bridge_cfg
            .imap_host
            .as_deref()
            .is_none_or(|s| s.trim().is_empty())
        {
            return Ok(json!({
                "ok": false,
                "error": "IRC email bridge IMAP host is not configured."
            }));
        }
        match crate::email::test_irc_bridge_connection(&bridge_cfg).await {
            Ok(v) if v["ok"].as_bool() == Some(true) => Ok(json!({
                "ok": true,
                "message": "IRC email bridge IMAP login confirmed."
            })),
            Ok(_) => Ok(json!({
                "ok": false,
                "error": "IRC email bridge rejected the credentials."
            })),
            Err(_) => Ok(json!({
                "ok": false,
                "error": "Could not connect to the IRC email bridge IMAP server."
            })),
        }
    }

    async fn probe_irc_network(&self, key: &str) -> Result<Value> {
        if self.load_secret_for_probe(key).await?.is_none() {
            return Ok(json!({"ok":false,"error":"Save an IRC credential first."}));
        }
        #[cfg(not(feature = "racer"))]
        {
            Ok(json!({
                "ok": false,
                "supported": false,
                "error": "IRC announcements module is disabled in this build."
            }))
        }
        #[cfg(feature = "racer")]
        {
            let snap = self.racer.status_snapshot();
            let networks = snap["networks"].as_array().cloned().unwrap_or_default();
            if networks.is_empty() {
                return Ok(json!({
                    "ok": false,
                    "error": "No IRC network is currently registered or connected."
                }));
            }
            let connected = networks
                .iter()
                .filter(|n| n["connected"].as_bool() == Some(true))
                .count();
            let joined_total: usize = networks
                .iter()
                .filter_map(|n| n["joined_channels"].as_array().map(Vec::len))
                .sum();
            if connected > 0 {
                Ok(json!({
                    "ok": true,
                    "message": format!("{connected}/{} IRC network(s) connected ({joined_total} channel(s) joined).", networks.len())
                }))
            } else {
                Ok(json!({
                    "ok": false,
                    "error": format!("0/{} IRC network(s) connected. Check NickServ auth and network status.", networks.len())
                }))
            }
        }
    }

    async fn probe_livetv_source(&self, key: &str) -> Result<Value> {
        let Some(source_id) = key.strip_prefix("livetv.source.").filter(|s| !s.is_empty()) else {
            return Ok(json!({"ok":false,"error":"Invalid Live TV source slot key."}));
        };
        #[cfg(not(feature = "live-tv"))]
        {
            let _ = source_id;
            Ok(json!({
                "ok": false,
                "supported": false,
                "error": "Live TV module is disabled in this build."
            }))
        }
        #[cfg(feature = "live-tv")]
        {
            match self
                .livetv
                .livetv_probe_source(json!({ "source_id": source_id }))
                .await
            {
                Ok(v) => {
                    let streams = v["total_live_streams"]
                        .as_u64()
                        .or_else(|| v["total_streams"].as_u64())
                        .unwrap_or(0);
                    let acct_status = v
                        .pointer("/account/status")
                        .and_then(Value::as_str)
                        .unwrap_or("active");
                    Ok(json!({
                        "ok": true,
                        "status_code": 200,
                        "endpoint_preview": format!("Live TV source {source_id}"),
                        "message": format!("Live TV source reachable ({streams} channel(s), status: {acct_status}).")
                    }))
                }
                Err(_) => Ok(json!({
                    "ok": false,
                    "endpoint_preview": format!("Live TV source {source_id}"),
                    "error": "Live TV source probe failed. Check provider URL, expiry, and credentials."
                })),
            }
        }
    }

    async fn probe_transmission_password(&self, key: &str) -> Result<Value> {
        let Some(password) = self.load_secret_for_probe(key).await? else {
            return Ok(json!({"ok":false,"error":"Save a Transmission password first."}));
        };
        #[cfg(not(feature = "bt-external"))]
        {
            let _ = password;
            Ok(json!({
                "ok": false,
                "supported": false,
                "error": "BitTorrent client support is disabled in this build."
            }))
        }
        #[cfg(feature = "bt-external")]
        {
            let (id, mut tx_cfg) = {
                let cfg = self.config.read().await;
                let Some((_, id, target)) = transmission_vault_target(&cfg, key) else {
                    return Ok(json!({
                        "ok": false,
                        "error": "Configure the matching Transmission instance first."
                    }));
                };
                (id, target.clone())
            };
            let validated = match validate_probe_url(&tx_cfg.url, true) {
                Ok(u) => u,
                Err(_) => {
                    return Ok(json!({
                        "ok": false,
                        "error": "Transmission RPC URL failed safety validation."
                    }))
                }
            };
            let endpoint = sanitize_endpoint_preview(validated.as_str());
            tx_cfg.password = Some(password);
            let backend = match monarr_clients::TransmissionBackend::new_named(&id, tx_cfg) {
                Ok(b) => b,
                Err(_) => {
                    return Ok(json!({
                        "ok": false,
                        "endpoint_preview": endpoint,
                        "error": "Invalid Transmission configuration."
                    }))
                }
            };
            match backend.ensure_capabilities().await {
                Ok(caps) => Ok(json!({
                    "ok": true,
                    "status_code": 200,
                    "endpoint_preview": endpoint,
                    "message": format!("Transmission RPC session OK (v{}, rpc {}).", caps.app_version, caps.rpc_version.unwrap_or(0))
                })),
                Err(_) => Ok(json!({
                    "ok": false,
                    "endpoint_preview": endpoint,
                    "error": "Transmission RPC authentication failed. Check URL, username, and password."
                })),
            }
        }
    }

    async fn probe_usenet_primary(&self) -> Result<Value> {
        let Some(password) = self
            .load_secret_for_probe("usenet.primary.password")
            .await?
        else {
            return Ok(json!({"ok":false,"error":"Save a Usenet provider password first."}));
        };
        #[cfg(not(feature = "usenet"))]
        {
            let _ = password;
            Ok(json!({
                "ok": false,
                "supported": false,
                "error": "Usenet support is disabled in this build."
            }))
        }
        #[cfg(feature = "usenet")]
        {
            let mut server = {
                let cfg = self.config.read().await;
                let Some(s) = primary_usenet_server(&cfg) else {
                    return Ok(json!({
                        "ok": false,
                        "error": "Configure a primary Usenet NNTP server first."
                    }));
                };
                s.clone()
            };
            if server.host.trim().is_empty()
                || server.port == 0
                || monarr_core::net::is_restricted_hostname(
                    &server.host,
                    monarr_core::net::IpScopePolicy::AllowPrivateButBlockMetadata,
                )
            {
                return Ok(json!({
                    "ok": false,
                    "error": "Usenet server host/port is empty or blocked by SSRF metadata policy."
                }));
            }
            let endpoint = format!(
                "{}:{} ({})",
                server.host,
                server.port,
                if server.use_tls { "NNTPS/TLS" } else { "NNTP" }
            );
            server.password = Some(password);
            match monarr_usenet::nntp::NntpClient::connect(&server).await {
                Ok(client) => {
                    client.quit().await;
                    Ok(json!({
                        "ok": true,
                        "endpoint_preview": endpoint,
                        "message": "NNTP AUTHINFO accepted."
                    }))
                }
                Err(_) => Ok(json!({
                    "ok": false,
                    "endpoint_preview": endpoint,
                    "error": "NNTP connection or authentication failed. Check server, port, TLS, and login."
                })),
            }
        }
    }

    async fn test_api_token(&self, key: &str) -> Result<Value> {
        let Some(token) = self.load_secret_for_probe(key).await? else {
            return Ok(json!({"ok":false,"error":"Save a credential before testing."}));
        };
        let http = self.http_pool.no_redirect_ssrf();
        let tvdb = key == "media.tvdb_api_key";
        let request = if tvdb {
            http.post("https://api4.thetvdb.com/v4/login")
                .json(&json!({"apikey":token.expose_secret()}))
        } else {
            http.get("https://api.github.com/user")
                .header("User-Agent", "Monarr")
                .bearer_auth(token.expose_secret())
        };
        let Ok(response) = request.timeout(Duration::from_secs(10)).send().await else {
            return Ok(json!({
                "ok": false,
                "error": "Could not reach the service. Check the connection and retry."
            }));
        };
        let status_code = response.status().as_u16();
        if !response.status().is_success() {
            let error = match status_code {
                401 => "Credential rejected. Check the saved value.",
                403 | 429 => "Request blocked. Check access limits and retry later.",
                _ => "The service could not confirm access. Try again later.",
            };
            return Ok(json!({"ok":false,"status_code":status_code,"error":error}));
        }
        let valid = monarr_kernel::read_bounded_json::<Value>(response, 256 * 1024)
            .await
            .is_ok_and(|v| {
                if tvdb {
                    v.pointer("/data/token")
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.trim().is_empty())
                } else {
                    v["id"].as_u64().is_some()
                        && v["login"].as_str().is_some_and(|s| !s.trim().is_empty())
                }
            });
        Ok(if valid {
            json!({"ok":true,"status_code":status_code,"message":"Service accepted the credential."})
        } else {
            json!({"ok":false,"status_code":status_code,"error":"Unexpected service response. Test again later."})
        })
    }

    pub(super) async fn vault_catalog(
        &self,
        cfg: &MonarrConfig,
        entries: Vec<SecretCatalogEntry>,
    ) -> Result<(Vec<Value>, Value)> {
        let revisions: HashMap<_, _> = entries
            .iter()
            .filter_map(|e| Some((e.key.clone(), e.updated_at.clone()?)))
            .collect();
        let configured: HashSet<_> = entries
            .iter()
            .filter(|e| e.configured)
            .map(|e| e.key.clone())
            .collect();
        let mut providers = json!({});
        for p in &cfg.arr.subtitles.providers {
            providers[p.id.to_ascii_lowercase()] = json!(p.enabled);
        }
        #[cfg(feature = "media-subtitles")]
        for p in monarr_postprocess::providers::list_subtitle_provider_states(&self.db).await? {
            providers[p.provider] = json!(p.enabled);
        }
        let mut required = HashSet::new();
        if cfg.modules.indexers {
            for r in self
                .db
                .list_native_indexers()
                .await?
                .into_iter()
                .filter(|r| r.enabled)
            {
                required.extend(
                    [
                        r.api_key_slot,
                        r.api_user_slot,
                        r.passkey_slot,
                        r.cookie_slot,
                    ]
                    .into_iter()
                    .flatten(),
                );
            }
        }
        if cfg.web.usenet_compat.enabled {
            required.insert("web.usenet_compat.api_key".into());
        }
        if cfg.modules.web
            && !configured.contains("web.auth_token")
            && !cfg.web.allow_unauthenticated_non_loopback
            && cfg
                .web
                .bind_addr
                .parse::<std::net::SocketAddr>()
                .is_ok_and(|a| !a.ip().is_loopback())
            && !super::bootstrap::admin_sign_in_available(&self.db, cfg).await?
        {
            required.insert("web.auth_token".into());
        }
        if cfg.modules.plex
            && cfg
                .effective_plex_config()
                .url
                .as_ref()
                .is_some_and(|s| !s.trim().is_empty())
        {
            required.insert("plex.token".into());
        }
        let checks = self.checks().await?;
        let checks = checks.as_ref().expect("initialized checks");
        let mut output = Vec::with_capacity(entries.len());
        let mut priority = HashMap::new();
        for e in entries {
            let key = e.key.as_str();
            let desc = vault_descriptor(key, &e.label);
            let mut row =
                serde_json::to_value(&e).map_err(|e| MonarrError::Internal(e.to_string()))?;
            if key == "web.auth_token" {
                row["startup_override"] = self.web_token_startup_override.into();
                // A stored replacement may be shadowed on restart. Only show the
                // masked hint for the token that the server currently accepts.
                if let Some(active) = runtime_secret_fallback(cfg, key) {
                    row["hint"] = mask_secret_hint(&active).into();
                }
            }
            row["service"] = desc.service.into();
            row["category"] = desc.category.into();
            row["credential"] = desc.label.into();
            row["label"] = desc.label.into();
            row["check_kind"] = desc.check_kind.into();
            row["test_kind"] = desc.legacy_test_kind.into();
            // Honor KNOWN_SECRETS `verifies_live` for additive API compatibility while
            // `check_kind` is the canonical live-probe classification used by the UI.
            row["verifies_live"] =
                (desc.check_kind == "live" && (!e.known || e.verifies_live)).into();
            row["settings_route"] = desc.settings_route.into();
            row["auth_scheme"] = desc.auth_scheme.into();
            row["endpoint_preview"] = endpoint_preview_for(cfg, key).into();
            if let Some(c) = desc.companion {
                row["companion_key"] = c.into();
            }
            if let Some(pid) = desc.pair_id {
                row["pair_id"] = pid.into();
            }
            if let Some(pl) = desc.pair_label {
                row["pair_label"] = pl.into();
            }
            if let Some(pr) = desc.pair_role {
                row["pair_role"] = pr.into();
            }
            if let Some(sib) = desc.sibling_api_key {
                row["sibling_api_key"] = sib.into();
            }
            row["manage_mode"] = manage_mode(key).into();
            row["manage_route"] = manage_route(key).into();
            row["removable"] = is_removable_entry(key, e.updated_at.as_deref()).into();
            // Retain old names in the API for compatibility, but show only real
            // stored legacy values alongside the preferred primary slots.
            row["alias_only"] =
                (matches!(key, "qbit.password" | "qbit.api_key") && e.updated_at.is_none()).into();

            let saved = e.configured;
            let login = matches!(key, OS_USER | OS_PASS);
            let paired = desc
                .companion
                .is_some_and(|other| configured.contains(other));
            // Exclude the field being edited. Saving the last missing field
            // can test the complete login immediately.
            let test_blocked = login && (!paired || !configured.contains(OS_KEY));
            if login {
                row["test_blocked"] = test_blocked.into();
            }
            let provider = match key {
                OS_KEY | OS_USER | OS_PASS => Some("opensubtitles"),
                SUBDL => Some("subdl"),
                _ => None,
            };
            let disabled = provider.is_some_and(|id| {
                !cfg.modules.media_subtitles || !cfg.arr.subtitles.enabled || providers[id] == false
            });
            let enabled = provider.is_some_and(|id| providers[id] == true);
            let record = &checks[key];
            // Ignore older failure receipts for incomplete logins.
            let current = saved
                && !test_blocked
                && record.is_object()
                && record["version"] == version(&self.vault, cfg, &revisions, key);
            if key == OS_KEY {
                row["api_plan"] = match record["api_plan"].as_str() {
                    Some(plan @ ("free" | "paid")) if current => plan.into(),
                    _ => "unknown".into(),
                };
            }
            let (status, detail) = if is_retired_prowlarr_key(key) {
                (
                    "not_needed",
                    if !e.description.is_empty() {
                        e.description.as_str()
                    } else {
                        "External Prowlarr integration is retired — Monarr runs native indexers and Prowlarr-compatible routes built in."
                    },
                )
            } else if current && record["status"].is_string() {
                row["tested_at"] = record["tested_at"].clone();
                if record["evidence"].is_object() {
                    row["evidence"] = record["evidence"].clone();
                }
                if record["status"] == "verified" {
                    opensubtitles_evidence(key, record, &mut row);
                }
                (
                    record["status"].as_str().unwrap_or("untested"),
                    record["detail"].as_str().unwrap_or(""),
                )
            } else if monarr_core::is_usenet_archive_slot(key) && !saved {
                ("attention", "Add the ZIP password to resume this transfer.")
            } else if disabled {
                ("not_needed", "This subtitle provider is disabled.")
            } else if saved && test_blocked {
                ("untested", "Saved. Complete account setup to test sign-in.")
            } else if login && !saved && paired {
                (
                    "attention",
                    if key == OS_PASS {
                        "Add your password here to test account sign-in."
                    } else {
                        "Add your username here to test account sign-in."
                    },
                )
            } else if !saved
                && key == OS_KEY
                && (configured.contains(OS_USER) || configured.contains(OS_PASS))
            {
                ("attention", "Add an API key to use OpenSubtitles.")
            } else if !saved && (required.contains(key) || paired || (enabled && !login)) {
                ("attention", "Add this credential to finish setup.")
            } else if !saved && login {
                (
                    "optional",
                    "Add both account fields to use personal VIP benefits.",
                )
            } else if !saved
                && (key.starts_with("media.podnapisi_") || key.starts_with("media.addic7ed_"))
            {
                (
                    "not_needed",
                    "This provider works without account credentials.",
                )
            } else if !saved
                && (key.starts_with("clients.qbittorrent.")
                    && qbit_vault_target(cfg, key).is_none()
                    || key == "web.usenet_compat.api_key" && !cfg.web.usenet_compat.enabled)
            {
                ("not_needed", "This integration is not configured.")
            } else if !saved {
                ("optional", optional_detail(key, e.description.as_str()))
            } else if desc.companion.is_some() && !paired {
                ("attention", "Add the missing credential to test this pair.")
            } else {
                (
                    "untested",
                    match (key, desc.check_kind) {
                        (OS_KEY, _) => "Test API access. Paid API plans apply to this key.",
                        (OS_USER | OS_PASS, _) => "Test your account login and VIP membership.",
                        (_, "inbound_token") => {
                            "Inbound Monarr access key. Inspect auth header usage."
                        }
                        (_, "announce_key") => "Announce passkey. Never probed over HTTP.",
                        _ if e.updated_at.is_none() => {
                            "Loaded from configuration. Test live to confirm access."
                        }
                        _ => "Test live to confirm access.",
                    },
                )
            };
            row["status"] = status.into();
            row["status_detail"] = detail.into();
            let rank = if status == "attention" {
                0
            } else if saved {
                1
            } else {
                2
            };
            let service_rank = priority.entry(desc.service).or_insert(rank);
            *service_rank = rank.min(*service_rank);
            output.push(row);
        }
        // Group each service once. Keep the API key above optional login fields.
        output.sort_by(|a, b| {
            let a = a["service"].as_str().unwrap_or("");
            let b = b["service"].as_str().unwrap_or("");
            (priority[a], a).cmp(&(priority[b], b))
        });
        Ok((output, providers))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn descriptor_covers_all_required_credentials() {
        for key in [OS_KEY, OS_USER, OS_PASS, SUBDL] {
            let d = vault_descriptor(key, key);
            assert_eq!(d.check_kind, "live");
            assert_eq!(d.settings_route, "settings/profiles?tab=subtitles");
        }
        let btn_api = vault_descriptor("btn.api_key", "");
        assert_eq!(btn_api.check_kind, "live");
        assert_eq!(btn_api.settings_route, "settings/indexers");

        let btn_pk = vault_descriptor("btn.passkey", "");
        assert_eq!(btn_pk.check_kind, "announce_key");
        assert_eq!(btn_pk.legacy_test_kind, "local");
        assert_eq!(btn_pk.sibling_api_key, Some("btn.api_key"));

        let ptp_pk = vault_descriptor("ptp.passkey", "");
        assert_eq!(ptp_pk.check_kind, "announce_key");
        assert_eq!(ptp_pk.sibling_api_key, Some("ptp.api_key"));

        for key in [CAPMAIL_TOKEN, MUDDLEMAIL_TOKEN] {
            let d = vault_descriptor(key, "old");
            assert_eq!(d.label, "CapMail provisioning token");
            assert_eq!(d.check_kind, "live");
            assert_eq!(d.settings_route, "settings/notifications");
            assert_eq!(d.auth_scheme, "Bearer (CapMail MCP)");
        }
        let ep = vault_descriptor("email.password", "");
        assert_eq!(ep.check_kind, "live");
        assert_eq!(ep.settings_route, "settings/notifications");

        for key in ["irc.nickserv_password", "racer.irc_bridge.password"] {
            let d = vault_descriptor(key, "");
            assert_eq!(d.check_kind, "live");
            assert_eq!(d.settings_route, "ops/automation?tab=irc");
        }
        let lt = vault_descriptor("livetv.source.iptv-1", "Main IPTV");
        assert_eq!(lt.check_kind, "live");
        assert_eq!(lt.settings_route, "ops/livetv");

        for key in [
            "web.auth_token",
            "mcp.auth_token",
            "web.seerr_compat_api_key",
            "web.usenet_compat.api_key",
            "web.sonarr_compat_api_key",
            "web.radarr_compat_api_key",
            "web.lidarr_compat_api_key",
            "web.torznab_api_key",
        ] {
            let d = vault_descriptor(key, "");
            assert_eq!(d.check_kind, "inbound_token", "{key}");
            assert_eq!(d.legacy_test_kind, "runtime", "{key}");
            assert_eq!(d.settings_route, "settings/system", "{key}");
        }
    }

    #[test]
    fn known_and_dynamic_slots_map_to_specific_services() {
        for spec in monarr_core::vault::KNOWN_SECRETS {
            let d = vault_descriptor(spec.key, spec.label);
            assert_ne!(
                d.service, "Other credentials",
                "known secret {} fell into Other credentials",
                spec.key
            );
            assert_ne!(
                d.category, "Custom",
                "known secret {} fell into Custom category",
                spec.key
            );
        }
        for (key, expected_service, expected_category) in [
            ("swarm.billing_token", "Monarr Mycelium", "Private swarm"),
            ("ptp.passkey", "PassThePopcorn", "Indexers"),
            ("bhd.passkey", "BeyondHD", "Indexers"),
            ("blu.passkey", "Blutopia", "Indexers"),
            ("aither.passkey", "Aither", "Indexers"),
            ("red.passkey", "Redacted", "Indexers"),
            ("ops.passkey", "Orpheus", "Indexers"),
            ("mtv.passkey", "MoreThanTV", "Indexers"),
            ("tl.passkey", "TorrentLeech", "Indexers"),
            ("ipt.passkey", "IPTorrents", "Indexers"),
            ("ant.passkey", "Anthelion", "Indexers"),
            ("ggn.passkey", "GazelleGames", "Indexers"),
            ("mam.passkey", "MyAnonamouse", "Indexers"),
            ("youtube.oauth.tokens.yt-primary", "YouTube", "Sources"),
            ("native_idx.btn-1.api_key", "Indexers", "Indexers"),
            ("notif.discord.webhook", "Notifications", "Notifications"),
            (
                "notifications.smtp.password",
                "Notifications",
                "Notifications",
            ),
            ("notifiarr.api_key", "Notifications", "Notifications"),
            ("clients.nzbget.password", "NZBGet", "Downloads"),
            ("web.sonarr_compat_api_key", "Monarr", "Access"),
            ("web.radarr_compat_api_key", "Monarr", "Access"),
            ("web.lidarr_compat_api_key", "Monarr", "Access"),
            ("web.torznab_api_key", "Monarr", "Access"),
            ("email.capmail_provision_token", "Email", "Notifications"),
            ("email.muddlemail_provision_token", "Email", "Notifications"),
            ("livetv.source.src-1", "Live TV", "Sources"),
            ("irc.ann-1.nickserv_password", "IRC", "Announcements"),
            ("racer.irc_bridge.password", "IRC", "Announcements"),
            ("usenet.archive.job-1", "Usenet archives", "Downloads"),
            ("usenet.backup.password", "Usenet", "Downloads"),
        ] {
            let d = vault_descriptor(key, "Fallback label");
            assert_eq!(
                (d.service, d.category),
                (expected_service, expected_category),
                "unexpected grouping for {key}"
            );
        }
    }

    #[test]
    fn probe_evidence_redacts_secrets_and_queries() {
        let secret = "super-secret-token-98765";
        let ev = redact_evidence(
            ProbeEvidence {
                status_code: Some(401),
                latency_ms: Some(42),
                summary: format!("Rejected {secret}"),
                error: Some(format!("Bad header Bearer {secret}")),
                recovery_hint: Some(format!("Check {secret} in settings")),
                tested_at: "2026-12-26T00:00:00Z".into(),
                endpoint_preview: format!(
                    "https://user:{secret}@mail.example.com:8443/mcp?token={secret}#frag"
                ),
                auth_scheme: "Bearer (CapMail MCP)".into(),
            },
            &[secret],
        );
        let serialized = serde_json::to_string(&ev).unwrap();
        assert!(!serialized.contains(secret), "leaked secret: {serialized}");
        assert!(ev.summary.starts_with("Rejected "));
        assert!(!ev.summary.contains("[REDACTED_URL]"));
        assert!(!ev.endpoint_preview.contains('?'));
        assert!(!ev.endpoint_preview.contains('#'));
        assert!(!ev.endpoint_preview.contains("user:"));
        assert_eq!(ev.endpoint_preview, "https://mail.example.com:8443/mcp");
        assert_eq!(
            sanitize_endpoint_preview("Monarr HTTP · /api/v1/*"),
            "Monarr HTTP · /api/v1/*"
        );
    }

    #[test]
    fn validate_probe_url_blocks_empty_metadata_and_userinfo() {
        assert!(validate_probe_url("", true).is_err());
        assert!(validate_probe_url("file:///etc/passwd", true).is_err());
        assert!(validate_probe_url("http://169.254.169.254/latest/meta-data", true).is_err());
        assert!(
            validate_probe_url("http://metadata.google.internal/computeMetadata", true).is_err()
        );
        assert!(validate_probe_url("https://user:pass@example.com/mcp", true).is_err());
        assert!(validate_probe_url("http://192.168.1.10:8080/mcp", true).is_ok());
        assert!(validate_probe_url("http://192.168.1.10:8080/mcp", false).is_err());
        assert!(validate_probe_url("https://mail.example.com/mcp", false).is_ok());
    }

    #[tokio::test]
    async fn btn_passkey_never_performs_http_and_reports_announce_key() {
        let dir =
            std::env::temp_dir().join(format!("monarr-vault-btn-pk-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        struct CleanDir(std::path::PathBuf);
        impl Drop for CleanDir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _guard = CleanDir(dir.clone());
        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = dir.clone();
        cfg.general.db_path = Some(dir.join("monarr.db"));
        cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
        let rt = MonarrRuntime::build(cfg).await.expect("build runtime");
        rt.secrets_set(
            "btn.passkey",
            json!({"value": "0123456789abcdef0123456789abcdef"}),
        )
        .await
        .unwrap();
        let res = rt.check_credential("btn.passkey").await.unwrap();
        assert_eq!(res["ok"], true);
        assert_eq!(res["check_kind"], "announce_key");
        assert_eq!(res["status"], "local");
        assert!(res["message"].as_str().unwrap().contains("No tracker HTTP"));
        assert!(!res.to_string().contains("0123456789abcdef0123456789abcdef"));
    }

    #[test]
    fn prowlarr_is_retired_and_anti_lockout_slots_are_not_removable() {
        for key in ["prowlarr.api_key", "arr_sync.prowlarr.legacy.api_key"] {
            let d = vault_descriptor(key, "Old label");
            assert_eq!(
                (d.service, d.category, d.label),
                ("Prowlarr (Retired)", "Legacy", "Retired API key")
            );
            assert_eq!(manage_mode(key), "retired");
            assert_eq!(check_kind(key), "local");
            assert!(is_removable_entry(key, Some("2026-12-25T00:00:00Z")));
            assert!(!is_removable_entry(key, None));
        }
        assert!(!is_removable_entry(
            "web.auth_token",
            Some("2026-12-25T00:00:00Z")
        ));
        assert!(!is_removable_entry(
            "artwork.hmac_secret",
            Some("2026-12-25T00:00:00Z")
        ));
        assert!(is_removable_entry(
            "media.opensubtitles_username",
            Some("2026-12-25T00:00:00Z")
        ));
        assert!(!is_removable_entry("media.opensubtitles_username", None));
    }

    #[test]
    fn manage_metadata_and_optional_details_are_descriptive() {
        assert_eq!(
            manage_mode("youtube.oauth.tokens.yt-primary"),
            "oauth_managed"
        );
        assert_eq!(
            manage_route("youtube.oauth.tokens.yt-primary"),
            "/library/youtube"
        );
        assert_eq!(manage_mode("plex.token"), "oauth_or_token");
        assert_eq!(manage_route("plex.token"), "/ops/plex");
        assert_eq!(manage_mode("ptp.passkey"), "passkey_import");
        assert_eq!(manage_route("ptp.passkey"), "/settings/indexers");
        assert_eq!(manage_mode("livetv.source.src-1"), "settings_managed");
        assert_eq!(manage_route("livetv.source.src-1"), "/ops/livetv");
        assert_eq!(
            manage_mode("irc.ann-1.nickserv_password"),
            "settings_managed"
        );
        assert_eq!(
            manage_route("irc.ann-1.nickserv_password"),
            "/ops/automation"
        );
        assert_eq!(
            manage_mode("email.capmail_provision_token"),
            "settings_managed"
        );
        assert_eq!(
            manage_route("email.capmail_provision_token"),
            "/settings/notifications"
        );
        assert_eq!(manage_mode("clients.nzbget.password"), "settings_managed");
        assert_eq!(manage_route("clients.nzbget.password"), "/settings/setup");
        assert_eq!(manage_mode("media.tmdb_api_key"), "vault_direct");
        assert_eq!(manage_route("media.tmdb_api_key"), "/settings/profiles");
        assert_eq!(manage_route("web.auth_token"), "/settings/system");
        assert_eq!(
            optional_detail("media.tmdb_api_key", "Powers TMDB metadata."),
            "Powers TMDB metadata."
        );
        assert_ne!(optional_detail("custom.opt", ""), "No value saved.");
    }

    #[test]
    fn paired_descriptors_are_symmetric_and_expose_pair_metadata() {
        let pairs = [
            (OS_USER, OS_PASS, "opensubtitles.account", "Account login"),
            ("ptp.api_user", "ptp.api_key", "ptp.api", "API credentials"),
            (
                "hdbits.username",
                "hdbits.passkey",
                "hdbits.api",
                "API login",
            ),
            (
                "filelist.username",
                "filelist.passkey",
                "filelist.api",
                "API login",
            ),
            (
                "media.addic7ed_username",
                "media.addic7ed_password",
                "addic7ed.account",
                "Account login",
            ),
            (
                "media.podnapisi_username",
                "media.podnapisi_password",
                "podnapisi.account",
                "Account login",
            ),
        ];
        for (a_key, b_key, pair_id, pair_label) in pairs {
            let a = vault_descriptor(a_key, "");
            let b = vault_descriptor(b_key, "");
            assert_eq!(a.companion, Some(b_key), "{a_key}");
            assert_eq!(b.companion, Some(a_key), "{b_key}");
            assert_eq!(a.pair_id, Some(pair_id), "{a_key}");
            assert_eq!(b.pair_id, Some(pair_id), "{b_key}");
            assert_eq!(a.pair_label, Some(pair_label), "{a_key}");
            assert_eq!(b.pair_label, Some(pair_label), "{b_key}");
            assert_eq!(a.pair_role, Some("primary"), "{a_key}");
            assert_eq!(b.pair_role, Some("secondary"), "{b_key}");
        }
    }
}
