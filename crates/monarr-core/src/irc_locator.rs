use crate::error::Result;
use crate::secret::SecretString;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use url::Url;

const SENSITIVE_QUERY_KEYS: &[&str] = &[
    "passkey",
    "authkey",
    "torrent_pass",
    "rsskey",
    "rss_key",
    "apikey",
    "api_key",
    "token",
    "secret",
    "auth",
    "password",
    "pass",
];

/// Secret-free locator emitted by IRC announce monitors onto `EventBus` and `racer_announces`.
/// Never embeds passkeys, authkeys, or RSS keys.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum IrcAnnounceLocator {
    TorrentId {
        tracker: String,
        torrent_id: String,
        slug: Option<String>,
    },
    InfoHash {
        tracker: String,
        info_hash: String,
    },
    Staged {
        announce_id: String,
    },
}

pub type IrcDownloadLocator = IrcAnnounceLocator;

const MAX_TRACKER_HOST_LEN: usize = 128;
const MAX_TORRENT_ID_LEN: usize = 20;
const MAX_SLUG_LEN: usize = 128;
const MAX_ANNOUNCE_ID_LEN: usize = 128;

/// Validate an IRC locator tracker host (`^[a-z0-9.-]{1,128}$`, no `..`, no leading/trailing `.`/`-`).
pub fn is_valid_irc_tracker_host(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= MAX_TRACKER_HOST_LEN
        && !host.starts_with('.')
        && !host.ends_with('.')
        && !host.starts_with('-')
        && !host.ends_with('-')
        && !host.contains("..")
        && host
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'-'))
}

/// Validate a numeric IRC torrent ID (`^[0-9]{1,20}$`).
pub fn is_valid_irc_torrent_id(val: &str) -> bool {
    !val.is_empty() && val.len() <= MAX_TORRENT_ID_LEN && val.bytes().all(|b| b.is_ascii_digit())
}

/// Validate a hex BitTorrent info-hash (`40` SHA-1 v1 or `64` SHA-256 v2 ASCII hex chars).
pub fn is_valid_irc_info_hash(val: &str) -> bool {
    matches!(val.len(), 40 | 64) && val.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Validate an IRC release slug (`^[A-Za-z0-9._-]{1,128}$`, rejecting `..`, leading `.`, and
/// all URL/query/path/LIKE-percent delimiters).
pub fn is_valid_irc_slug(val: &str) -> bool {
    !val.is_empty()
        && val.len() <= MAX_SLUG_LEN
        && !val.starts_with('.')
        && !val.contains("..")
        && val
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Validate a staged announce identifier (`^[A-Za-z0-9._-]{1,128}$`, no `..`, no leading `.`).
pub fn is_valid_irc_announce_id(val: &str) -> bool {
    is_valid_irc_slug(val) && val.len() <= MAX_ANNOUNCE_ID_LEN
}

impl IrcAnnounceLocator {
    pub fn is_irc_locator(raw: &str) -> bool {
        raw.trim().starts_with("irc://")
    }

    pub fn tracker_key(&self) -> Option<&str> {
        match self {
            Self::TorrentId { tracker, .. } | Self::InfoHash { tracker, .. } => Some(tracker),
            Self::Staged { .. } => None,
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        if !trimmed.starts_with("irc://")
            || trimmed.bytes().any(|b| b < 0x20 || b == 0x7f)
            || trimmed.contains('\\')
            || trimmed.contains('%')
            || trimmed.contains("..")
        {
            return None;
        }
        let parsed = Url::parse(trimmed).ok()?;
        if parsed.scheme() != "irc"
            || !parsed.username().is_empty()
            || parsed.password().is_some()
            || parsed.port().is_some()
            || parsed.fragment().is_some()
        {
            return None;
        }
        for (k, _) in parsed.query_pairs() {
            let lower = k.to_ascii_lowercase();
            if SENSITIVE_QUERY_KEYS.contains(&lower.as_str()) {
                return None;
            }
        }
        let host = parsed.host_str()?.trim().to_ascii_lowercase();
        if !is_valid_irc_tracker_host(&host) {
            return None;
        }
        let segments: Vec<&str> = parsed
            .path_segments()
            .map(|iter| iter.filter(|s| !s.is_empty()).collect())
            .unwrap_or_default();

        if host == "staged" {
            let announce_id = segments.first()?.trim();
            if segments.len() != 1
                || parsed.query().is_some()
                || !is_valid_irc_announce_id(announce_id)
            {
                return None;
            }
            return Some(Self::Staged {
                announce_id: announce_id.to_string(),
            });
        }

        if segments.len() != 2 {
            return None;
        }
        let kind = segments[0];
        let val = segments[1].trim();
        if val.is_empty() {
            return None;
        }
        match kind {
            "torrent" => {
                if !is_valid_irc_torrent_id(val) {
                    return None;
                }
                let mut slug: Option<String> = None;
                for (k, v) in parsed.query_pairs() {
                    if k != "slug" || slug.is_some() {
                        return None;
                    }
                    let trimmed_slug = v.trim();
                    if !is_valid_irc_slug(trimmed_slug) {
                        return None;
                    }
                    slug = Some(trimmed_slug.to_string());
                }
                Some(Self::TorrentId {
                    tracker: host,
                    torrent_id: val.to_string(),
                    slug,
                })
            }
            "hash" => {
                if parsed.query().is_some() || !is_valid_irc_info_hash(val) {
                    return None;
                }
                Some(Self::InfoHash {
                    tracker: host,
                    info_hash: val.to_ascii_lowercase(),
                })
            }
            _ => None,
        }
    }

    pub fn to_uri(&self) -> String {
        match self {
            Self::TorrentId {
                tracker,
                torrent_id,
                slug,
            } => {
                let t = tracker.trim().to_ascii_lowercase();
                let id = torrent_id.trim();
                match slug.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    Some(s) => {
                        let mut url = Url::parse(&format!("irc://{t}/torrent/{id}"))
                            .unwrap_or_else(|_| Url::parse("irc://unknown/torrent/0").unwrap());
                        url.query_pairs_mut().append_pair("slug", s);
                        url.to_string()
                    }
                    None => format!("irc://{t}/torrent/{id}"),
                }
            }
            Self::InfoHash { tracker, info_hash } => {
                format!(
                    "irc://{}/hash/{}",
                    tracker.trim().to_ascii_lowercase(),
                    info_hash.trim().to_ascii_lowercase()
                )
            }
            Self::Staged { announce_id } => format!("irc://staged/{}", announce_id.trim()),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ResolvedDownloadSpec {
    pub indexer_id: Option<String>,
    pub tracker_key: String,
    pub download_url: SecretString,
    pub extra_headers: Vec<(String, SecretString)>,
    pub no_proxy: bool,
}

#[derive(Debug, Clone)]
pub struct ResolvedTorrentBytes {
    pub bytes: Vec<u8>,
    pub indexer_id: Option<String>,
    pub tracker_key: String,
    pub filename: Option<String>,
}

/// Decoupled resolver trait implemented by `IndexerHub` (`monarr-indexers`) and consumed by
/// `monarr-media` / `monarr-crossseed` / `monarr-racer` without crate cycles.
#[async_trait]
pub trait AnnounceDownloadResolver: Send + Sync {
    async fn resolve_announced_download_url(
        &self,
        announce_url: &str,
    ) -> Result<ResolvedDownloadSpec>;

    async fn fetch_announced_torrent_bytes(
        &self,
        announce_url: &str,
        max_bytes: usize,
    ) -> Result<ResolvedTorrentBytes>;
}

/// Decoupled resolver trait for BTN torrent IDs (`irc://btn/torrent/<id>`), implemented by
/// `BtnJsonRpcClient` (`monarr-indexers`) and consumed by `RacerAnnounceResolver` (`monarr-racer`).
#[async_trait]
pub trait BtnTorrentIdResolver: Send + Sync {
    async fn resolve_btn_torrent_id(&self, torrent_id: &str) -> Result<ResolvedDownloadSpec>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_formats_all_locator_variants() {
        let tid = IrcAnnounceLocator::parse("irc://BTN/torrent/9116").unwrap();
        assert_eq!(
            tid,
            IrcAnnounceLocator::TorrentId {
                tracker: "btn".to_string(),
                torrent_id: "9116".to_string(),
                slug: None,
            }
        );
        assert_eq!(tid.to_uri(), "irc://btn/torrent/9116");

        let slugged =
            IrcAnnounceLocator::parse("irc://bhd/torrent/12345?slug=My.Release.2026").unwrap();
        assert_eq!(
            slugged,
            IrcAnnounceLocator::TorrentId {
                tracker: "bhd".to_string(),
                torrent_id: "12345".to_string(),
                slug: Some("My.Release.2026".to_string()),
            }
        );
        assert_eq!(
            slugged.to_uri(),
            "irc://bhd/torrent/12345?slug=My.Release.2026"
        );

        let hashed =
            IrcAnnounceLocator::parse("irc://ptp/hash/0123456789ABCDEF0123456789abcdef01234567")
                .unwrap();
        assert_eq!(
            hashed.to_uri(),
            "irc://ptp/hash/0123456789abcdef0123456789abcdef01234567"
        );

        let hashed_v2 = IrcAnnounceLocator::parse(
            "irc://ptp/hash/0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF",
        )
        .unwrap();
        assert_eq!(
            hashed_v2.to_uri(),
            "irc://ptp/hash/0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
        );

        let staged = IrcAnnounceLocator::parse("irc://staged/ann-123").unwrap();
        assert_eq!(staged.to_uri(), "irc://staged/ann-123");
    }

    #[test]
    fn rejects_locators_with_embedded_secrets() {
        assert!(IrcAnnounceLocator::parse("irc://btn/torrent/1?passkey=secret").is_none());
        assert!(IrcAnnounceLocator::parse("irc://user:pass@btn/torrent/1").is_none());
        assert!(IrcAnnounceLocator::parse("https://btn.example/1").is_none());
    }

    #[test]
    fn rejects_invalid_info_hashes_torrent_ids_and_slugs() {
        for bad in [
            "irc://btn/hash/%",
            "irc://btn/hash/AABBCCDD",
            "irc://btn/hash/0123456789abcdef0123456789abcdef0123456%",
            "irc://btn/hash/0123456789abcdef0123456789abcdef0123456_",
            "irc://btn/hash/zzzz456789abcdef0123456789abcdef01234567",
            "irc://btn/hash/0123456789abcdef0123456789abcdef01234567?extra=1",
            "irc://btn/torrent/123&action=details",
            "irc://btn/torrent/abc",
            "irc://btn/torrent/123456789012345678901",
            "irc://bhd/torrent/123?slug=../../admin",
            "irc://bhd/torrent/123?slug=foo%2fbar",
            "irc://bhd/torrent/123?slug=foo&action=details",
            "irc://bhd/torrent/123?slug=.hidden",
            "irc://bhd/torrent/123?slug=a&slug=b",
            "irc://bhd/torrent/123?other=1",
            "irc://staged/../escape",
            "irc://staged/ann-1?foo=bar",
            "irc://btn:8080/torrent/1",
            "irc://btn/torrent/1#frag",
        ] {
            assert!(
                IrcAnnounceLocator::parse(bad).is_none(),
                "expected invalid locator rejection for '{bad}'"
            );
        }
    }
}
