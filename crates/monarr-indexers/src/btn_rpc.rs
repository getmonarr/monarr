use async_trait::async_trait;
use chrono::{DateTime, NaiveDateTime, Utc};
use monarr_core::config::IndexerConfig;
use monarr_core::irc_locator::{
    BtnTorrentIdResolver, ResolvedDownloadSpec as IrcResolvedDownloadSpec,
};
use monarr_core::{
    redact_url_secrets, IndexerClient, IndexerSearchIntent, MediaKind, MonarrError,
    ReleaseCandidate, ResolvedDownloadSpec, Result, SearchQuery, SecretString,
};
use monarr_db::PersistentHourlyQuotaBudget;
use monarr_kernel::http::SsrfValidatingResolver;
use reqwest::redirect::Policy;
use reqwest::Client;
use serde::de::{DeserializeOwned, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::RwLock;
use tracing::{debug, warn};

const BTN_DEFAULT_API_URL: &str = "https://api.broadcasthe.net/";
const BTN_DEFAULT_HOURLY_CAP: u32 = 150;
const BTN_DEFAULT_RESERVE: u32 = 30;
const BTN_DEFAULT_TTL_SECS: u64 = 120;
const BTN_MAX_CACHE_ENTRIES: usize = 32;
const BTN_INTEL_CACHE_TTL_SECS: u64 = 600;
const BTN_INTEL_ERROR_CACHE_TTL_SECS: u64 = 60;
const BTN_INTEL_FETCH_TIMEOUT_SECS: u64 = 15;

/// Environment variables checked so private-tracker HTTP clients warn when proxy env vars exist
/// while `.no_proxy()` bypasses them.
const ENV_PROXY_VARS: &[&str] = &[
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "http_proxy",
    "https_proxy",
    "all_proxy",
];

pub fn detect_active_env_proxies() -> Vec<String> {
    ENV_PROXY_VARS
        .iter()
        .filter_map(|name| {
            std::env::var(name)
                .ok()
                .filter(|v| !v.trim().is_empty())
                .map(|_| (*name).to_string())
        })
        .collect()
}

/// Build an HTTP client that unconditionally ignores process proxy environment variables
/// (`.no_proxy()`), logging a warning if proxy env vars are present.
pub fn build_no_proxy_http_client(context: &str) -> Result<Client> {
    let active_proxies = detect_active_env_proxies();
    if !active_proxies.is_empty() {
        warn!(
            context = %context,
            env_vars = ?active_proxies,
            "proxy environment variables detected; forcing direct .no_proxy() transport for strict private tracker compliance"
        );
    }
    static SHARED_NO_PROXY_CLIENT: std::sync::OnceLock<std::result::Result<Client, String>> =
        std::sync::OnceLock::new();
    match SHARED_NO_PROXY_CLIENT.get_or_init(|| {
        Client::builder()
            .no_proxy()
            .redirect(Policy::none())
            .dns_resolver(Arc::new(
                SsrfValidatingResolver::allow_private_block_metadata(),
            ))
            .timeout(Duration::from_secs(20))
            .user_agent("Monarr/0.1.0")
            .build()
            .map_err(|e| format!("no_proxy http client build failed: {e}"))
    }) {
        Ok(client) => Ok(client.clone()),
        Err(msg) => Err(MonarrError::Network(msg.clone())),
    }
}

fn is_btn_host_str(host: &str) -> bool {
    let clean = host
        .trim()
        .trim_matches(['[', ']'])
        .trim_end_matches('.')
        .to_ascii_lowercase();
    clean == "broadcasthe.net"
        || clean.ends_with(".broadcasthe.net")
        || clean == "landof.tv"
        || clean.ends_with(".landof.tv")
}

/// Strictly verify a BTN download URL to enforce zero-HTML-crawling compliance.
///
/// Parses with `url::Url` (rejecting malformed URLs and non-HTTP(S) schemes) and verifies that
/// BTN hosts (`broadcasthe.net` / `*.broadcasthe.net`, `landof.tv` / `*.landof.tv`) target only
/// exact path `/torrents.php` with an exact `("action", "download")` query parameter (blocking
/// `series.php`, `rules.php`, `kb.php`, `user.php`, `?x=action=download`, and conflicting actions).
pub fn assert_safe_btn_download_url(raw_url: &str) -> Result<()> {
    let parsed = url::Url::parse(raw_url.trim()).map_err(|_| {
        MonarrError::Policy("BTN anti-scraping guard: invalid BTN download URL".into())
    })?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(MonarrError::Policy(
            "BTN anti-scraping guard: refusing non-HTTP(S) BTN URL".into(),
        ));
    }
    let host = parsed.host_str().unwrap_or_default();
    if is_btn_host_str(host) || parsed.path().eq_ignore_ascii_case("/torrents.php") {
        let has_valid_path = parsed.path() == "/torrents.php";
        let mut saw_download = false;
        let mut conflicting_action = false;
        for (k, v) in parsed.query_pairs() {
            if k.eq_ignore_ascii_case("action") {
                if v.eq_ignore_ascii_case("download") {
                    saw_download = true;
                } else {
                    conflicting_action = true;
                }
            }
        }
        if !has_valid_path || !saw_download || conflicting_action {
            return Err(MonarrError::Policy(
                "BTN anti-scraping guard: refusing non-download BTN HTML URL".into(),
            ));
        }
    }
    Ok(())
}

/// Escape SQL `LIKE` special characters (`\`, `%`, `_`) before sending partial filters
/// to BTN's `getTorrents` JSON-RPC v1 API.
pub fn escape_btn_like(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '\\' | '%' | '_' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out
}

/// Strict BTN JSON-RPC v1 `1.1.0` category values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BtnCategory {
    Episode,
    Season,
}

impl BtnCategory {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Episode => "Episode",
            Self::Season => "Season",
        }
    }
}

/// Strict BTN JSON-RPC v1 `1.1.0` origin values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BtnOrigin {
    Scene,
    P2P,
    Internal,
    None,
}

impl BtnOrigin {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Scene => "Scene",
            Self::P2P => "P2P",
            Self::Internal => "Internal",
            Self::None => "None",
        }
    }
}

/// Strict BTN JSON-RPC v1 `1.1.0` resolution values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BtnResolution {
    #[serde(rename = "SD")]
    Sd,
    #[serde(rename = "720p")]
    P720,
    #[serde(rename = "1080p")]
    P1080,
    #[serde(rename = "1080i")]
    I1080,
    #[serde(rename = "2160p")]
    P2160,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct BtnSearchFilter {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tvdb: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tvrage: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub imdb: Option<String>,
    /// Single 40-char SHA-1 infohash or JSON array of infohashes (BTN v1 `hash` filter).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hash: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub release: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub series: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub category: Option<BtnCategory>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin: Option<BtnOrigin>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub container: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub codec: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolution: Option<BtnResolution>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub age: Option<String>,
}

fn de_u64_lenient<'de, D>(deserializer: D) -> std::result::Result<u64, D::Error>
where
    D: Deserializer<'de>,
{
    let val = serde_json::Value::deserialize(deserializer)?;
    parse_value_u64(&val).ok_or_else(|| serde::de::Error::custom("expected u64 or numeric string"))
}

fn de_opt_u64_lenient<'de, D>(deserializer: D) -> std::result::Result<Option<u64>, D::Error>
where
    D: Deserializer<'de>,
{
    let val = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(val.and_then(|v| parse_value_u64(&v)))
}

fn de_opt_u32_lenient<'de, D>(deserializer: D) -> std::result::Result<Option<u32>, D::Error>
where
    D: Deserializer<'de>,
{
    let val = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(val
        .and_then(|v| parse_value_u64(&v))
        .and_then(|n| u32::try_from(n).ok()))
}

fn de_opt_i64_lenient<'de, D>(deserializer: D) -> std::result::Result<Option<i64>, D::Error>
where
    D: Deserializer<'de>,
{
    let val = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(val.and_then(|v| match v {
        serde_json::Value::Number(n) => n.as_i64(),
        serde_json::Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }))
}

fn de_opt_u64_positive<'de, D>(deserializer: D) -> std::result::Result<Option<u64>, D::Error>
where
    D: Deserializer<'de>,
{
    let val = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(val.and_then(|v| parse_value_u64(&v)).filter(|&n| n > 0))
}

fn de_opt_imdb_id<'de, D>(deserializer: D) -> std::result::Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let val = Option::<serde_json::Value>::deserialize(deserializer)?;
    let raw = match val {
        None | Some(serde_json::Value::Null) => return Ok(None),
        Some(serde_json::Value::Number(n)) => n.to_string(),
        Some(serde_json::Value::String(s)) => s,
        _ => return Ok(None),
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "0" {
        return Ok(None);
    }
    let digits = trimmed.strip_prefix("tt").unwrap_or(trimmed);
    if digits.is_empty() || digits == "0" {
        return Ok(None);
    }
    Ok(Some(format!("tt{digits}")))
}

fn parse_value_u64(val: &serde_json::Value) -> Option<u64> {
    match val {
        serde_json::Value::Number(n) => n.as_u64(),
        serde_json::Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                None
            } else {
                trimmed.parse::<u64>().ok()
            }
        }
        _ => None,
    }
}

/// Parse BTN `Ratio` values where `"--"` represents infinite/uninitialized (`None`)
/// and `"-0.00"` normalizes cleanly to `Some(0.0)`.
pub fn parse_btn_ratio(raw: &str) -> Option<f64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "--" {
        return None;
    }
    if trimmed == "-0.00" || trimmed == "-0" || trimmed == "-0.0" {
        return Some(0.0);
    }
    trimmed.parse::<f64>().ok()
}

fn de_opt_ratio_lenient<'de, D>(deserializer: D) -> std::result::Result<Option<f64>, D::Error>
where
    D: Deserializer<'de>,
{
    let val = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(val.and_then(|v| match v {
        serde_json::Value::Number(n) => n.as_f64(),
        serde_json::Value::String(s) => parse_btn_ratio(&s),
        _ => None,
    }))
}

/// Parse BTN `SnatchTime` (`YYYY-MM-DD HH:MM:SS` UTC or Unix epoch string/number).
pub fn parse_btn_snatch_time(raw: &str) -> Option<DateTime<Utc>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "0000-00-00 00:00:00" {
        return None;
    }
    if let Ok(ts) = trimmed.parse::<i64>() {
        if ts > 0 {
            return DateTime::from_timestamp(ts, 0);
        }
        return None;
    }
    if let Ok(dt) = NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%d %H:%M:%S") {
        return Some(DateTime::<Utc>::from_naive_utc_and_offset(dt, Utc));
    }
    DateTime::parse_from_rfc3339(trimmed)
        .ok()
        .map(|d| d.with_timezone(&Utc))
}

fn de_map_or_empty<'de, D, V>(deserializer: D) -> std::result::Result<HashMap<String, V>, D::Error>
where
    D: Deserializer<'de>,
    V: DeserializeOwned,
{
    struct MapOrEmptyVisitor<V>(std::marker::PhantomData<V>);

    impl<'de, V: DeserializeOwned> Visitor<'de> for MapOrEmptyVisitor<V> {
        type Value = HashMap<String, V>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a map, empty array, or null")
        }

        fn visit_none<E: serde::de::Error>(self) -> std::result::Result<Self::Value, E> {
            Ok(HashMap::new())
        }

        fn visit_unit<E: serde::de::Error>(self) -> std::result::Result<Self::Value, E> {
            Ok(HashMap::new())
        }

        fn visit_seq<A: SeqAccess<'de>>(
            self,
            mut seq: A,
        ) -> std::result::Result<Self::Value, A::Error> {
            while seq.next_element::<IgnoredAny>()?.is_some() {}
            Ok(HashMap::new())
        }

        fn visit_map<A: MapAccess<'de>>(
            self,
            mut map: A,
        ) -> std::result::Result<Self::Value, A::Error> {
            let mut out = HashMap::new();
            while let Some((k, v)) = map.next_entry::<String, V>()? {
                out.insert(k, v);
            }
            Ok(out)
        }
    }

    deserializer.deserialize_any(MapOrEmptyVisitor(std::marker::PhantomData))
}

fn de_vec_or_empty<'de, D, V>(deserializer: D) -> std::result::Result<Vec<V>, D::Error>
where
    D: Deserializer<'de>,
    V: DeserializeOwned,
{
    struct VecOrEmptyVisitor<V>(std::marker::PhantomData<V>);

    impl<'de, V: DeserializeOwned> Visitor<'de> for VecOrEmptyVisitor<V> {
        type Value = Vec<V>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a sequence, map, or null")
        }

        fn visit_none<E: serde::de::Error>(self) -> std::result::Result<Self::Value, E> {
            Ok(Vec::new())
        }

        fn visit_unit<E: serde::de::Error>(self) -> std::result::Result<Self::Value, E> {
            Ok(Vec::new())
        }

        fn visit_seq<A: SeqAccess<'de>>(
            self,
            mut seq: A,
        ) -> std::result::Result<Self::Value, A::Error> {
            let mut out = Vec::new();
            while let Some(v) = seq.next_element::<V>()? {
                out.push(v);
            }
            Ok(out)
        }

        fn visit_map<A: MapAccess<'de>>(
            self,
            mut map: A,
        ) -> std::result::Result<Self::Value, A::Error> {
            let mut out = Vec::new();
            while let Some((_k, v)) = map.next_entry::<String, V>()? {
                out.push(v);
            }
            Ok(out)
        }
    }

    deserializer.deserialize_any(VecOrEmptyVisitor(std::marker::PhantomData))
}

#[derive(Debug, Clone, Copy, Default)]
struct LatestClassPoint {
    as_of_ms: Option<i64>,
    count: u64,
}

#[derive(Debug, Deserialize)]
struct StreamStatPair(
    #[serde(default, deserialize_with = "de_opt_i64_lenient")] Option<i64>,
    #[serde(default, deserialize_with = "de_opt_u64_lenient")] Option<u64>,
);

struct LatestSeriesSeed;

impl<'de> serde::de::DeserializeSeed<'de> for LatestSeriesSeed {
    type Value = Option<LatestClassPoint>;

    fn deserialize<D: Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> std::result::Result<Self::Value, D::Error> {
        struct SeriesVisitor;

        impl<'de> Visitor<'de> for SeriesVisitor {
            type Value = Option<LatestClassPoint>;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("array of [timestamp, count] pairs")
            }

            fn visit_none<E: serde::de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(None)
            }

            fn visit_unit<E: serde::de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(None)
            }

            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut best: Option<LatestClassPoint> = None;
                while let Some(pair) = seq.next_element::<StreamStatPair>()? {
                    let Some(count) = pair.1 else { continue };
                    let ts = pair.0;
                    let replace = match best {
                        None => true,
                        Some(cur) => ts > cur.as_of_ms,
                    };
                    if replace {
                        best = Some(LatestClassPoint {
                            as_of_ms: ts,
                            count,
                        });
                    }
                }
                Ok(best)
            }
        }

        deserializer.deserialize_any(SeriesVisitor)
    }
}

fn de_user_stats_latest<'de, D>(
    deserializer: D,
) -> std::result::Result<HashMap<String, LatestClassPoint>, D::Error>
where
    D: Deserializer<'de>,
{
    struct StatsMapVisitor;

    impl<'de> Visitor<'de> for StatsMapVisitor {
        type Value = HashMap<String, LatestClassPoint>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("map of BTN class to [ts, count] series")
        }

        fn visit_none<E: serde::de::Error>(self) -> std::result::Result<Self::Value, E> {
            Ok(HashMap::new())
        }

        fn visit_unit<E: serde::de::Error>(self) -> std::result::Result<Self::Value, E> {
            Ok(HashMap::new())
        }

        fn visit_seq<A: SeqAccess<'de>>(
            self,
            mut seq: A,
        ) -> std::result::Result<Self::Value, A::Error> {
            while seq.next_element::<IgnoredAny>()?.is_some() {}
            Ok(HashMap::new())
        }

        fn visit_map<A: MapAccess<'de>>(
            self,
            mut map: A,
        ) -> std::result::Result<Self::Value, A::Error> {
            let mut out = HashMap::new();
            while let Some(class) = map.next_key::<String>()? {
                if let Some(latest) = map.next_value_seed(LatestSeriesSeed)? {
                    out.insert(class, latest);
                }
            }
            Ok(out)
        }
    }

    deserializer.deserialize_any(StatsMapVisitor)
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct BtnTorrent {
    #[serde(default, deserialize_with = "de_opt_u64_lenient", alias = "GroupId")]
    pub group_id: Option<u64>,
    #[serde(
        default,
        rename = "TorrentID",
        alias = "TorrentId",
        deserialize_with = "de_opt_u64_lenient"
    )]
    pub torrent_id: Option<u64>,
    #[serde(default)]
    pub series: String,
    #[serde(default)]
    pub series_banner: Option<String>,
    #[serde(default)]
    pub series_poster: Option<String>,
    #[serde(
        default,
        deserialize_with = "de_opt_u64_positive",
        alias = "TvdbID",
        alias = "TVDBID",
        alias = "TVDBId"
    )]
    pub tvdb_id: Option<u64>,
    #[serde(
        default,
        deserialize_with = "de_opt_imdb_id",
        alias = "ImdbID",
        alias = "IMDBID",
        alias = "IMDBId"
    )]
    pub imdb_id: Option<String>,
    #[serde(default)]
    pub release_name: String,
    #[serde(default)]
    pub group_name: String,
    #[serde(default)]
    pub category: String,
    #[serde(default)]
    pub origin: String,
    #[serde(default)]
    pub container: String,
    #[serde(default)]
    pub codec: String,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub resolution: String,
    #[serde(default, deserialize_with = "de_u64_lenient")]
    pub size: u64,
    #[serde(default, deserialize_with = "de_opt_u32_lenient")]
    pub seeders: Option<u32>,
    #[serde(default, deserialize_with = "de_opt_u32_lenient")]
    pub leechers: Option<u32>,
    #[serde(default, deserialize_with = "de_opt_u64_lenient")]
    pub snatched: Option<u64>,
    #[serde(default, deserialize_with = "de_opt_i64_lenient")]
    pub time: Option<i64>,
    #[serde(default)]
    pub info_hash: Option<String>,
    #[serde(default, alias = "DownloadURL")]
    pub download_url: SecretString,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct BtnGetTorrentsResult {
    #[serde(default, deserialize_with = "de_u64_lenient")]
    pub results: u64,
    #[serde(default, deserialize_with = "de_map_or_empty")]
    pub torrents: HashMap<String, BtnTorrent>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct BtnSnatchlistTorrentInfo {
    #[serde(default)]
    pub group_name: String,
    #[serde(default)]
    pub series: String,
    #[serde(default, deserialize_with = "de_opt_u32_lenient")]
    pub year: Option<u32>,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub container: String,
    #[serde(default)]
    pub codec: String,
    #[serde(default)]
    pub resolution: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct BtnSnatchlistEntry {
    #[serde(
        default,
        rename = "TorrentID",
        alias = "TorrentId",
        deserialize_with = "de_opt_u64_lenient"
    )]
    pub torrent_id: Option<u64>,
    #[serde(default, deserialize_with = "de_u64_lenient")]
    pub downloaded: u64,
    #[serde(default, deserialize_with = "de_u64_lenient")]
    pub uploaded: u64,
    #[serde(default, deserialize_with = "de_opt_ratio_lenient")]
    pub ratio: Option<f64>,
    #[serde(default, deserialize_with = "de_u64_lenient", alias = "SeedTime")]
    pub seedtime: u64,
    #[serde(default, deserialize_with = "de_opt_u32_lenient")]
    pub is_seeding: Option<u32>,
    #[serde(default)]
    pub snatch_time: Option<String>,
    #[serde(default)]
    pub torrent_info: Option<BtnSnatchlistTorrentInfo>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct BtnSnatchlistResult {
    #[serde(default, deserialize_with = "de_u64_lenient")]
    pub results: u64,
    #[serde(default, deserialize_with = "de_map_or_empty")]
    pub torrents: HashMap<String, BtnSnatchlistEntry>,
}

/// Sanitized `userInfo` projection: PII (`Username`, `Email`) is held behind `SecretString`
/// so debug logs and serialized reports never expose member identity.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct BtnUserInfo {
    #[serde(default, deserialize_with = "de_opt_u64_lenient", alias = "UserID")]
    pub user_id: Option<u64>,
    #[serde(default)]
    pub username: SecretString,
    #[serde(default)]
    pub email: SecretString,
    #[serde(default)]
    pub class: String,
    #[serde(default, deserialize_with = "de_opt_u64_lenient")]
    pub upload: Option<u64>,
    #[serde(default, deserialize_with = "de_opt_u64_lenient")]
    pub download: Option<u64>,
    #[serde(default, deserialize_with = "de_opt_ratio_lenient")]
    pub ratio: Option<f64>,
    #[serde(default, deserialize_with = "de_opt_u64_lenient")]
    pub bonus: Option<u64>,
    #[serde(default, deserialize_with = "de_opt_u64_lenient")]
    pub lumens: Option<u64>,
    #[serde(default, deserialize_with = "de_opt_u32_lenient", alias = "HnR")]
    pub hn_r: Option<u32>,
    #[serde(default)]
    pub snatch_time: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct BtnNewSeriesEntry {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub banner: String,
    #[serde(rename = "ID", default, deserialize_with = "de_u64_lenient")]
    pub id: u64,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct BtnNewSeriesResult {
    #[serde(default, deserialize_with = "de_map_or_empty")]
    pub series: HashMap<String, BtnNewSeriesEntry>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct BtnSeriesDetail {
    #[serde(default, deserialize_with = "de_u64_lenient")]
    pub id: u64,
    #[serde(default)]
    pub name: String,
    #[serde(default, deserialize_with = "de_u64_lenient")]
    pub group_count: u64,
    #[serde(default, deserialize_with = "de_u64_lenient")]
    pub torrent_count: u64,
    #[serde(default, deserialize_with = "de_u64_lenient")]
    pub seeders: u64,
    #[serde(default, deserialize_with = "de_opt_u64_positive")]
    pub tvdb_id: Option<u64>,
    #[serde(default)]
    pub status: String,
    #[serde(default, deserialize_with = "de_opt_imdb_id")]
    pub imdb_id: Option<String>,
}

/// Validate and normalize a 40-character hex v1 BitTorrent infohash so SQL `LIKE`
/// metacharacters (`%`, `_`, `\`) can never be injected into BTN `getTorrents({"hash": ...})`.
pub fn validate_sha1_infohash(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.len() == 40 && trimmed.chars().all(|c| c.is_ascii_hexdigit()) {
        Some(trimmed.to_ascii_lowercase())
    } else {
        None
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct RawBtnPostRecord {
    #[serde(default)]
    title: String,
    #[serde(default)]
    body: String,
    #[serde(default, deserialize_with = "de_opt_i64_lenient")]
    time: Option<i64>,
    #[serde(default)]
    author: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BtnPostRecord {
    pub id: String,
    pub title: String,
    pub excerpt: String,
    pub time_unix: Option<i64>,
    pub author: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BtnClassStat {
    pub class: String,
    pub count: u64,
    pub as_of_ms: Option<i64>,
}

#[derive(Debug, Clone, Deserialize)]
struct RawBtnUserStatsResult {
    #[serde(default, deserialize_with = "de_user_stats_latest")]
    results: HashMap<String, LatestClassPoint>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct RawBtnInboxConversation {
    #[serde(rename = "ID", default, deserialize_with = "de_u64_lenient")]
    id: u64,
    #[serde(default)]
    subject: String,
    #[serde(default, deserialize_with = "de_opt_u32_lenient")]
    unread: Option<u32>,
    #[serde(default, deserialize_with = "de_opt_u32_lenient")]
    sticky: Option<u32>,
    #[serde(rename = "UserID", default)]
    user_id: Option<serde_json::Value>,
    #[serde(default, deserialize_with = "de_opt_i64_lenient")]
    date: Option<i64>,
}

#[derive(Debug, Clone, Deserialize)]
struct RawBtnInboxResult {
    #[serde(default, deserialize_with = "de_vec_or_empty")]
    results: Vec<RawBtnInboxConversation>,
    #[serde(rename = "MaxPages", default, deserialize_with = "de_opt_u32_lenient")]
    max_pages: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BtnInboxConversation {
    pub id: u64,
    pub subject: String,
    pub unread: bool,
    pub sticky: bool,
    pub is_system_notice: bool,
    pub date_unix: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BtnInboxResult {
    pub max_pages: u32,
    pub unread_count: usize,
    pub conversations: Vec<BtnInboxConversation>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BtnIntelSnapshot {
    pub news: Vec<BtnPostRecord>,
    pub tv_news: Vec<BtnPostRecord>,
    pub blog: Vec<BtnPostRecord>,
    pub user_stats: Vec<BtnClassStat>,
    pub inbox: BtnInboxResult,
    pub errors: BTreeMap<String, String>,
    pub fetched_at: DateTime<Utc>,
}

fn sanitize_btn_prose(raw: &str, max_chars: usize) -> String {
    let mut plain = String::with_capacity(raw.len().min(max_chars + 64));
    let mut in_bb = false;
    let mut in_html = false;
    for ch in raw.chars() {
        match ch {
            '[' if !in_html => in_bb = true,
            ']' if in_bb => in_bb = false,
            '<' if !in_bb => in_html = true,
            '>' if in_html => in_html = false,
            _ if !in_bb && !in_html => plain.push(ch),
            _ => {}
        }
    }
    let scrubbed: String = plain
        .split_whitespace()
        .map(|tok| {
            let lower = tok.to_ascii_lowercase();
            if lower.contains("authkey=")
                || lower.contains("torrent_pass=")
                || lower.contains("passkey=")
            {
                "[REDACTED_TOKEN]".to_string()
            } else {
                tok.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join(" ");
    let mut out: String = scrubbed.chars().take(max_chars).collect();
    if scrubbed.chars().count() > max_chars {
        out.push_str("...");
    }
    out
}

#[derive(Debug, Serialize)]
struct JsonRpc10Request<'a> {
    method: &'a str,
    params: serde_json::Value,
    id: String,
}

#[derive(Debug, Deserialize)]
struct JsonRpc10Error {
    code: i64,
    message: String,
}

#[derive(Debug, Deserialize)]
struct JsonRpc10RawResponse {
    #[serde(default)]
    result: Option<serde_json::Value>,
    #[serde(default)]
    error: Option<JsonRpc10Error>,
}

#[derive(Debug)]
enum BtnRpcCallError {
    Rpc { code: i64, message: String },
    Other(MonarrError),
}

impl BtnRpcCallError {
    fn is_fatal(&self) -> bool {
        matches!(
            self,
            Self::Rpc {
                code: -32004..=-32001,
                ..
            }
        )
    }

    fn short_circuits_batch(&self) -> bool {
        if self.is_fatal() {
            return true;
        }
        matches!(
            self,
            Self::Other(MonarrError::Indexer { message, .. })
                if message.starts_with("rate limited")
                    || message.starts_with("circuit open")
                    || message.starts_with("hourly quota exhausted")
                    || message.contains("yielded for")
                    || message == "search cancelled"
        )
    }

    fn into_monarr_error(self, indexer_id: &str) -> MonarrError {
        match self {
            Self::Rpc { code: -32004, message } => MonarrError::Policy(format!(
                "BTN API IP approval required (-32004): {message} — authorize this server's static egress IP in BTN User Settings before retrying (non-retryable)"
            )),
            Self::Rpc { code: -32002, message } => MonarrError::Indexer {
                indexer: indexer_id.to_string(),
                message: format!(
                    "BTN API rate/call limit exceeded (-32002): {message} — backoff until hourly quota resets"
                ),
            },
            Self::Rpc { code: 1002, message } => MonarrError::NotFound(format!(
                "BTN resource not found (1002): {message}"
            )),
            Self::Rpc { code, message } => MonarrError::Indexer {
                indexer: indexer_id.to_string(),
                message: format!("BTN JSON-RPC error ({code}): {message}"),
            },
            Self::Other(err) => err,
        }
    }
}

#[derive(Clone)]
pub struct BtnJsonRpcClient {
    indexer_id: String,
    indexer_name: String,
    endpoint: String,
    api_key: SecretString,
    http: Client,
    next_id: Arc<AtomicU64>,
    // Bound to this client's credentials. An IP refusal prevents a fresh userInfo lookup.
    profile_id: Arc<AtomicU64>,
    cache_ttl: Duration,
    archive_review: bool,
    cache: Arc<RwLock<HashMap<String, (Instant, serde_json::Value)>>>,
    intel_cache: Arc<RwLock<Option<(Instant, BtnIntelSnapshot)>>>,
    intel_lock: Arc<tokio::sync::Mutex<()>>,
    budget: Arc<PersistentHourlyQuotaBudget>,
    gate: Arc<std::sync::RwLock<Option<Arc<crate::gate::ProviderGateCore>>>>,
}

impl BtnJsonRpcClient {
    pub fn from_config(cfg: &IndexerConfig) -> Result<Self> {
        let _ = crate::validate_indexer_url_for_kind(
            &cfg.url,
            &cfg.id,
            monarr_core::config::IndexerKind::BtnJsonRpc,
        )?;
        let http = build_no_proxy_http_client(&cfg.id)?;
        Ok(Self::from_parts(cfg, http))
    }

    pub fn from_parts(cfg: &IndexerConfig, http: Client) -> Self {
        let cap = cfg
            .max_queries_per_hour
            .unwrap_or(BTN_DEFAULT_HOURLY_CAP)
            .min(BTN_DEFAULT_HOURLY_CAP);
        let reserve = cfg.interactive_reserve.unwrap_or(BTN_DEFAULT_RESERVE);
        let budget = Arc::new(PersistentHourlyQuotaBudget::in_memory("btn", cap, reserve));
        Self::from_parts_with_budget(cfg, http, budget)
    }

    pub fn from_parts_with_budget(
        cfg: &IndexerConfig,
        http: Client,
        budget: Arc<PersistentHourlyQuotaBudget>,
    ) -> Self {
        let endpoint = if cfg.url.trim().is_empty() {
            BTN_DEFAULT_API_URL.to_string()
        } else {
            cfg.url.trim().to_string()
        };
        let api_key = cfg.api_key.clone().unwrap_or_else(|| SecretString::new(""));
        Self {
            indexer_id: cfg.id.clone(),
            indexer_name: cfg.name.clone(),
            endpoint,
            api_key,
            http,
            next_id: Arc::new(AtomicU64::new(1)),
            profile_id: Arc::new(AtomicU64::new(0)),
            cache_ttl: Duration::from_secs(BTN_DEFAULT_TTL_SECS),
            archive_review: false,
            cache: Arc::new(RwLock::new(HashMap::new())),
            intel_cache: Arc::new(RwLock::new(None)),
            intel_lock: Arc::new(tokio::sync::Mutex::new(())),
            budget,
            gate: Arc::new(std::sync::RwLock::new(None)),
        }
    }

    pub(crate) fn with_gate(self, gate: Arc<crate::gate::ProviderGateCore>) -> Self {
        self.set_gate(gate);
        self
    }

    pub(crate) fn set_gate(&self, gate: Arc<crate::gate::ProviderGateCore>) {
        *self.gate.write().unwrap_or_else(|e| e.into_inner()) = Some(gate);
    }

    pub fn new_with_client(cfg: &IndexerConfig, http: Client) -> Result<Self> {
        Ok(Self::from_parts(cfg, http))
    }

    pub fn budget(&self) -> &Arc<PersistentHourlyQuotaBudget> {
        &self.budget
    }

    pub(crate) fn profile_id(&self) -> Option<u64> {
        std::num::NonZeroU64::new(self.profile_id.load(Ordering::Relaxed)).map(|id| id.get())
    }

    fn remember_profile(&self, info: &BtnUserInfo) {
        if let Some(id) = info.user_id.filter(|&id| id > 0) {
            self.profile_id.store(id, Ordering::Relaxed);
        }
    }

    pub fn with_cache_ttl(mut self, ttl: Duration) -> Self {
        self.cache_ttl = ttl;
        self
    }

    /// Keep the configured account, quota and provider gate. Local test
    /// endpoints and cached search results cannot authorize archive cleanup.
    pub fn for_archive_review(&self) -> Option<Self> {
        if !matches!(
            self.endpoint.as_str(),
            BTN_DEFAULT_API_URL | "https://api.broadcasthe.net"
        ) || self.gate.read().ok()?.is_none()
        {
            return None;
        }
        let mut reader = self.clone().with_cache_ttl(Duration::ZERO);
        reader.archive_review = true;
        Some(reader)
    }

    // This is advisory. Never reserve calls, manufacture burst tokens,
    // or bypass the arbiter, quota or breaker at the actual send boundary.
    pub(crate) async fn archive_ready_in(&self, count: u32) -> Option<Duration> {
        if !self.archive_review || !(1..=2).contains(&count) {
            return None;
        }
        let gate = self.gate.read().ok()?.clone()?;
        gate.breaker.check_ready().ok()?;
        let (used, cap, reserve, _) = gate.quota.snapshot_shared().await.ok()?;
        if cap.saturating_sub(reserve).saturating_sub(used) < count {
            return None;
        }
        Some(
            gate.bucket
                .ready_in_for_intent(count, IndexerSearchIntent::BacklogHunt),
        )
    }

    /// Wait for the local rate bucket before starting verification. Only wait
    /// for admission, never retry a provider response or spend the reserve.
    pub async fn wait_archive_capacity(&self, pair: bool) -> Result<()> {
        let blocked = || MonarrError::Policy("BTN review capacity unavailable".into());
        let start = Instant::now();
        loop {
            crate::gate::check_cancelled()?;
            let count = if pair { 2 } else { 1 };
            let mut wait = self.archive_ready_in(count).await.ok_or_else(blocked)?;
            // A busy tracker may only have room for one call at a time.
            // The account evidence must still be fresh after the second call.
            if pair && start.elapsed() >= Duration::from_secs(65) {
                wait = self.archive_ready_in(1).await.ok_or_else(blocked)?;
            }
            if wait.is_zero() {
                return Ok(());
            }
            if start.elapsed() >= Duration::from_secs(120) {
                return Err(blocked());
            }
            tokio::time::sleep(wait.min(Duration::from_secs(5))).await;
        }
    }

    fn should_cache_raw_method(method: &str) -> bool {
        !matches!(
            method,
            "getUserStats" | "getNews" | "getTVNews" | "getBlog" | "getUserSnatchlist" | "getInbox"
        )
    }

    async fn call_typed<T: DeserializeOwned>(
        &self,
        method: &str,
        params: Vec<serde_json::Value>,
        intent: IndexerSearchIntent,
    ) -> Result<T> {
        self.call_typed_raw(method, params, intent)
            .await
            .map_err(|e| e.into_monarr_error(&self.indexer_id))
    }

    async fn call_typed_raw<T: DeserializeOwned>(
        &self,
        method: &str,
        params: Vec<serde_json::Value>,
        intent: IndexerSearchIntent,
    ) -> std::result::Result<T, BtnRpcCallError> {
        if self.api_key.is_empty() {
            return Err(BtnRpcCallError::Other(MonarrError::Config(format!(
                "BTN indexer '{}' requires a non-empty api_key",
                self.indexer_id
            ))));
        }
        crate::validate_indexer_url_for_kind(
            &self.endpoint,
            &self.indexer_id,
            monarr_core::config::IndexerKind::BtnJsonRpc,
        )
        .map_err(BtnRpcCallError::Other)?;

        let active_gate = crate::gate::ACTIVE_SEND_GATE.try_with(Clone::clone).ok();
        let cancel = active_gate
            .as_ref()
            .map(|g| g.cancel.clone())
            .unwrap_or_default();
        let owned_gate = self.gate.read().unwrap_or_else(|e| e.into_inner()).clone();
        let effective_gate = owned_gate
            .as_deref()
            .or_else(|| active_gate.as_ref().map(|g| &g.core));

        let _arbiter_permit = if let Some(gate) = effective_gate {
            if let Some(ref ag) = active_gate {
                ag.clear_rejection();
            }
            match gate.authorize_send(intent, &cancel, true).await {
                Ok(permit) => {
                    if let Some(ref ag) = active_gate {
                        ag.send_count.fetch_add(1, Ordering::Relaxed);
                    }
                    Some(permit)
                }
                Err(rej) => {
                    let msg = rej.message();
                    if let Some(ref ag) = active_gate {
                        ag.record_rejection(&rej);
                    }
                    return Err(BtnRpcCallError::Other(MonarrError::Indexer {
                        indexer: self.indexer_id.clone(),
                        message: msg,
                    }));
                }
            }
        } else {
            if cancel.is_cancelled() {
                return Err(BtnRpcCallError::Other(MonarrError::Indexer {
                    indexer: self.indexer_id.clone(),
                    message: "search cancelled".into(),
                }));
            }
            self.budget.try_acquire(intent).await.map_err(|msg| {
                BtnRpcCallError::Other(MonarrError::Indexer {
                    indexer: self.indexer_id.clone(),
                    message: msg,
                })
            })?;
            None
        };

        let mut full_params = Vec::with_capacity(1 + params.len());
        full_params.push(serde_json::Value::String(
            self.api_key.expose_secret().to_string(),
        ));
        full_params.extend(params);

        let req_id = format!(
            "monarr-btn-{}",
            self.next_id.fetch_add(1, Ordering::Relaxed)
        );
        let payload = JsonRpc10Request {
            method,
            params: serde_json::Value::Array(full_params),
            id: req_id,
        };

        let mut request = self.http.post(&self.endpoint);
        if self.archive_review {
            request = request.header(reqwest::header::CACHE_CONTROL, "no-cache, no-store");
        }
        let resp = request.json(&payload).send().await.map_err(|e| {
            let err_no_url = e.without_url();
            BtnRpcCallError::Other(MonarrError::Indexer {
                indexer: self.indexer_id.clone(),
                message: format!(
                    "BTN JSON-RPC request failed ({}): {}",
                    redact_url_secrets(&self.endpoint),
                    monarr_core::redact_embedded_urls(&err_no_url.to_string())
                ),
            })
        })?;

        if !resp.status().is_success() {
            let err = crate::http_status_error(
                &self.indexer_id,
                resp.status(),
                resp.headers(),
                "BTN JSON-RPC ",
            );
            return Err(BtnRpcCallError::Other(err));
        }

        if self.archive_review {
            use reqwest::header::{AGE, DATE};
            if resp.url().as_str() != BTN_DEFAULT_API_URL
                || resp.headers().get_all(AGE).iter().any(|v| v != "0")
                || resp.headers().get_all(DATE).iter().any(|v| {
                    v.to_str()
                        .ok()
                        .and_then(|raw| DateTime::parse_from_rfc2822(raw).ok())
                        .is_none_or(|ts| (Utc::now().timestamp() - ts.timestamp()).abs() > 60)
                })
            {
                return Err(BtnRpcCallError::Other(MonarrError::Policy(
                    "BTN response freshness is unverified".into(),
                )));
            }
        }

        let body_bytes =
            monarr_kernel::http::read_bounded_bytes(resp, crate::MAX_INDEXER_RESPONSE_BYTES)
                .await
                .map_err(|e| {
                    BtnRpcCallError::Other(MonarrError::Indexer {
                        indexer: self.indexer_id.clone(),
                        message: format!("failed to read BTN JSON-RPC response: {e}"),
                    })
                })?;

        let rpc_resp: JsonRpc10RawResponse = serde_json::from_slice(&body_bytes).map_err(|e| {
            BtnRpcCallError::Other(MonarrError::Indexer {
                indexer: self.indexer_id.clone(),
                message: format!("invalid BTN JSON-RPC {method} response: {e}"),
            })
        })?;

        // Check `error` BEFORE inspecting or deserializing `result` so a falsy non-null `result`
        // (e.g. `result: false`) can never mask a JSON-RPC error.
        if let Some(err) = rpc_resp.error {
            if err.code == -32002 {
                if let Some(gate) = effective_gate {
                    let (_, _, _, reset_in_secs) = gate.quota.snapshot();
                    let backoff_secs = i64::try_from(reset_in_secs).unwrap_or(3600).max(60);
                    let _ = gate.breaker.record_permanent_failure_transition(
                        format!(
                            "BTN API rate/call limit exceeded (-32002): {} — backoff until hourly quota resets",
                            err.message
                        ),
                        backoff_secs,
                    );
                }
            }
            return Err(BtnRpcCallError::Rpc {
                code: err.code,
                message: err.message,
            });
        }

        let result_val = rpc_resp.result.ok_or_else(|| {
            BtnRpcCallError::Other(MonarrError::Indexer {
                indexer: self.indexer_id.clone(),
                message: "BTN JSON-RPC response missing both result and error".into(),
            })
        })?;

        serde_json::from_value(result_val).map_err(|e| {
            BtnRpcCallError::Other(MonarrError::Indexer {
                indexer: self.indexer_id.clone(),
                message: format!("invalid BTN JSON-RPC {method} result: {e}"),
            })
        })
    }

    /// Execute a raw JSON-RPC 1.0 request against BTN (`method`, `params` array, non-empty `id`,
    /// no `"jsonrpc"` key). Small query responses are cached in-memory up to `cache_ttl`.
    pub async fn call_raw(
        &self,
        method: &str,
        params: Vec<serde_json::Value>,
        intent: IndexerSearchIntent,
    ) -> Result<serde_json::Value> {
        let cacheable = Self::should_cache_raw_method(method) && !self.cache_ttl.is_zero();
        let cache_key = if cacheable {
            format!(
                "{method}:{}",
                serde_json::to_string(&params).unwrap_or_default()
            )
        } else {
            String::new()
        };
        if cacheable {
            let guard = self.cache.read().await;
            if let Some((cached_at, val)) = guard.get(&cache_key) {
                if cached_at.elapsed() < self.cache_ttl {
                    return Ok(val.clone());
                }
            }
        }

        let result: serde_json::Value = self.call_typed(method, params, intent).await?;

        if cacheable {
            let mut guard = self.cache.write().await;
            let ttl = self.cache_ttl;
            guard.retain(|_, (ts, _)| ts.elapsed() < ttl);
            if guard.len() >= BTN_MAX_CACHE_ENTRIES {
                guard.clear();
            }
            guard.insert(cache_key, (Instant::now(), result.clone()));
        }

        Ok(result)
    }

    pub async fn get_torrents(
        &self,
        filter: &BtnSearchFilter,
        results_limit: usize,
        offset: usize,
        intent: IndexerSearchIntent,
    ) -> Result<BtnGetTorrentsResult> {
        let mut sanitized_filter = filter.clone();
        if let Some(hash_val) = sanitized_filter.hash.take() {
            sanitized_filter.hash = Some(match hash_val {
                serde_json::Value::String(s) => {
                    let valid = validate_sha1_infohash(&s).ok_or_else(|| {
                        MonarrError::Policy(
                            "invalid BTN info_hash filter (expected 40 hex chars)".into(),
                        )
                    })?;
                    serde_json::Value::String(valid)
                }
                serde_json::Value::Array(items) => {
                    let mut clean = Vec::with_capacity(items.len());
                    for item in items {
                        let Some(raw) = item.as_str() else {
                            return Err(MonarrError::Policy(
                                "invalid BTN info_hash filter entry (expected string)".into(),
                            ));
                        };
                        let valid = validate_sha1_infohash(raw).ok_or_else(|| {
                            MonarrError::Policy(
                                "invalid BTN info_hash filter entry (expected 40 hex chars)".into(),
                            )
                        })?;
                        clean.push(serde_json::Value::String(valid));
                    }
                    serde_json::Value::Array(clean)
                }
                _ => {
                    return Err(MonarrError::Policy(
                        "invalid BTN info_hash filter type".into(),
                    ));
                }
            });
        }
        let filter_val = serde_json::to_value(&sanitized_filter)
            .map_err(|e| MonarrError::Internal(format!("BTN filter serialize failed: {e}")))?;
        let raw = self
            .call_raw(
                "getTorrents",
                vec![
                    filter_val,
                    serde_json::json!(results_limit.clamp(1, 250)),
                    serde_json::json!(offset),
                ],
                intent,
            )
            .await?;
        serde_json::from_value::<BtnGetTorrentsResult>(raw).map_err(|e| MonarrError::Indexer {
            indexer: self.indexer_id.clone(),
            message: format!("failed to decode BTN getTorrents payload: {e}"),
        })
    }

    pub async fn user_info(&self) -> Result<BtnUserInfo> {
        self.user_info_with_intent(IndexerSearchIntent::Interactive)
            .await
    }

    pub async fn user_info_with_intent(&self, intent: IndexerSearchIntent) -> Result<BtnUserInfo> {
        let raw = self.call_raw("userInfo", Vec::new(), intent).await?;
        let info =
            serde_json::from_value::<BtnUserInfo>(raw).map_err(|e| MonarrError::Indexer {
                indexer: self.indexer_id.clone(),
                message: format!("failed to decode BTN userInfo payload: {e}"),
            })?;
        self.remember_profile(&info);
        Ok(info)
    }

    pub async fn get_user_snatchlist(
        &self,
        results_limit: usize,
        offset: usize,
    ) -> Result<BtnSnatchlistResult> {
        self.get_user_snatchlist_with_intent(
            results_limit,
            offset,
            IndexerSearchIntent::Interactive,
        )
        .await
    }

    pub async fn get_user_snatchlist_with_intent(
        &self,
        results_limit: usize,
        offset: usize,
        intent: IndexerSearchIntent,
    ) -> Result<BtnSnatchlistResult> {
        let raw = self
            .call_raw(
                "getUserSnatchlist",
                vec![
                    serde_json::json!(results_limit.clamp(1, 250)),
                    serde_json::json!(offset),
                ],
                intent,
            )
            .await?;
        serde_json::from_value::<BtnSnatchlistResult>(raw).map_err(|e| MonarrError::Indexer {
            indexer: self.indexer_id.clone(),
            message: format!("failed to decode BTN getUserSnatchlist payload: {e}"),
        })
    }

    pub async fn get_new_series(&self) -> Result<BtnNewSeriesResult> {
        let raw = self
            .call_raw("getNewSeries", Vec::new(), IndexerSearchIntent::BacklogHunt)
            .await?;
        serde_json::from_value::<BtnNewSeriesResult>(raw).map_err(|e| MonarrError::Indexer {
            indexer: self.indexer_id.clone(),
            message: format!("failed to decode BTN getNewSeries payload: {e}"),
        })
    }

    pub async fn get_series_by_id(&self, series_id: u64) -> Result<Option<BtnSeriesDetail>> {
        match self
            .call_raw(
                "getSeriesById",
                vec![serde_json::json!(series_id)],
                IndexerSearchIntent::BacklogHunt,
            )
            .await
        {
            Ok(raw) => serde_json::from_value::<BtnSeriesDetail>(raw)
                .map(Some)
                .map_err(|e| MonarrError::Indexer {
                    indexer: self.indexer_id.clone(),
                    message: format!("failed to decode BTN getSeriesById payload: {e}"),
                }),
            Err(MonarrError::NotFound(_)) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Batch-lookup torrents on BTN by exact 40-char SHA-1 v1 infohashes (chunked 25 hashes per RPC call
    /// so cross-seed pre-2023 scans stay well within the 150 calls/hour budget).
    pub async fn get_torrents_by_hashes(
        &self,
        hashes: &[String],
        intent: IndexerSearchIntent,
    ) -> Result<Vec<BtnTorrent>> {
        let mut normalized = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for h in hashes {
            if let Some(valid) = validate_sha1_infohash(h) {
                if seen.insert(valid.clone()) {
                    normalized.push(valid);
                }
            }
        }
        if normalized.is_empty() {
            return Ok(Vec::new());
        }

        let mut out = Vec::new();
        let mut seen_tids = std::collections::HashSet::new();
        for chunk in normalized.chunks(25) {
            crate::gate::check_cancelled()?;
            let filter = BtnSearchFilter {
                hash: Some(serde_json::json!(chunk)),
                ..Default::default()
            };
            let res = self.get_torrents(&filter, 250, 0, intent).await?;
            for (map_key, mut torrent) in res.torrents {
                if torrent
                    .info_hash
                    .as_deref()
                    .is_none_or(|s| s.trim().is_empty())
                    && chunk.len() == 1
                {
                    torrent.info_hash = Some(chunk[0].clone());
                } else if let Some(ref mut ih) = torrent.info_hash {
                    *ih = ih.trim().to_ascii_lowercase();
                }
                let dedup_key = torrent
                    .torrent_id
                    .map(|id| id.to_string())
                    .unwrap_or(map_key);
                if seen_tids.insert(dedup_key) {
                    out.push(torrent);
                }
            }
        }

        out.sort_by(|a, b| {
            a.torrent_id
                .cmp(&b.torrent_id)
                .then_with(|| a.release_name.cmp(&b.release_name))
        });
        Ok(out)
    }

    async fn fetch_post_feed(&self, method: &str) -> Result<Vec<BtnPostRecord>> {
        self.fetch_post_feed_raw(method)
            .await
            .map_err(|e| e.into_monarr_error(&self.indexer_id))
    }

    async fn fetch_post_feed_raw(
        &self,
        method: &str,
    ) -> std::result::Result<Vec<BtnPostRecord>, BtnRpcCallError> {
        let map: HashMap<String, RawBtnPostRecord> = self
            .call_typed_or_empty_map_raw(method, Vec::new(), IndexerSearchIntent::BacklogHunt)
            .await?;
        let mut posts: Vec<BtnPostRecord> = map
            .into_iter()
            .map(|(id, p)| BtnPostRecord {
                id,
                title: sanitize_btn_prose(&p.title, 180),
                excerpt: sanitize_btn_prose(&p.body, 280),
                time_unix: p.time,
                author: p
                    .author
                    .map(|a| a.trim().to_string())
                    .filter(|a| !a.is_empty()),
            })
            .collect();
        posts.sort_by(|a, b| {
            b.time_unix.cmp(&a.time_unix).then_with(|| {
                b.id.parse::<u64>()
                    .unwrap_or(0)
                    .cmp(&a.id.parse::<u64>().unwrap_or(0))
            })
        });
        Ok(posts)
    }

    async fn call_typed_or_empty_map_raw<V: DeserializeOwned>(
        &self,
        method: &str,
        params: Vec<serde_json::Value>,
        intent: IndexerSearchIntent,
    ) -> std::result::Result<HashMap<String, V>, BtnRpcCallError> {
        #[derive(Deserialize)]
        #[serde(transparent)]
        struct EmptyOrMap<V: DeserializeOwned>(
            #[serde(deserialize_with = "de_map_or_empty")] HashMap<String, V>,
        );
        let wrapped: EmptyOrMap<V> = self.call_typed_raw(method, params, intent).await?;
        Ok(wrapped.0)
    }

    pub async fn get_news(&self) -> Result<Vec<BtnPostRecord>> {
        self.fetch_post_feed("getNews").await
    }

    pub async fn get_tv_news(&self) -> Result<Vec<BtnPostRecord>> {
        self.fetch_post_feed("getTVNews").await
    }

    pub async fn get_blog(&self) -> Result<Vec<BtnPostRecord>> {
        self.fetch_post_feed("getBlog").await
    }

    async fn get_user_stats_raw(&self) -> std::result::Result<Vec<BtnClassStat>, BtnRpcCallError> {
        let parsed: RawBtnUserStatsResult = self
            .call_typed_raw("getUserStats", Vec::new(), IndexerSearchIntent::BacklogHunt)
            .await?;
        let mut stats: Vec<BtnClassStat> = parsed
            .results
            .into_iter()
            .map(|(class, latest)| BtnClassStat {
                class,
                count: latest.count,
                as_of_ms: latest.as_of_ms,
            })
            .collect();
        stats.sort_by(|a, b| a.class.cmp(&b.class));
        Ok(stats)
    }

    pub async fn get_user_stats(&self) -> Result<Vec<BtnClassStat>> {
        self.get_user_stats_raw()
            .await
            .map_err(|e| e.into_monarr_error(&self.indexer_id))
    }

    /// Read-only list of inbox headers (`getInbox`); never fetches conversation bodies (`getInboxConversation`)
    /// or sends messages (`sendInboxConversation`), and strips `Username`/`UserID` PII before returning.
    pub async fn get_inbox(&self, page: u32) -> Result<BtnInboxResult> {
        self.get_inbox_raw(page)
            .await
            .map_err(|e| e.into_monarr_error(&self.indexer_id))
    }

    async fn get_inbox_raw(
        &self,
        page: u32,
    ) -> std::result::Result<BtnInboxResult, BtnRpcCallError> {
        let parsed: RawBtnInboxResult = match self
            .call_typed_raw(
                "getInbox",
                vec![serde_json::json!(page.max(1))],
                IndexerSearchIntent::BacklogHunt,
            )
            .await
        {
            Ok(parsed) => parsed,
            Err(BtnRpcCallError::Rpc {
                code: 0,
                ref message,
            }) if message.trim().eq_ignore_ascii_case("Max Pages: 0") => {
                debug!(
                    indexer = %self.indexer_id,
                    page,
                    "BTN getInbox returned Max Pages: 0 (empty inbox)"
                );
                return Ok(BtnInboxResult {
                    max_pages: 0,
                    unread_count: 0,
                    conversations: Vec::new(),
                });
            }
            Err(e) => return Err(e),
        };
        let conversations: Vec<BtnInboxConversation> = parsed
            .results
            .into_iter()
            .map(|c| {
                let subject = sanitize_btn_prose(&c.subject, 200);
                let uid_empty = match &c.user_id {
                    None | Some(serde_json::Value::Null) => true,
                    Some(serde_json::Value::String(s)) => s.trim().is_empty() || s.trim() == "0",
                    Some(serde_json::Value::Number(n)) => n.as_u64() == Some(0),
                    _ => false,
                };
                let subj_l = subject.to_ascii_lowercase();
                let is_system_notice = uid_empty
                    || subj_l.contains("notice")
                    || subj_l.contains("warning")
                    || subj_l.contains("ip ")
                    || subj_l.contains("h&r");
                BtnInboxConversation {
                    id: c.id,
                    subject,
                    unread: c.unread.unwrap_or(0) > 0,
                    sticky: c.sticky.unwrap_or(0) > 0,
                    is_system_notice,
                    date_unix: c.date,
                }
            })
            .collect();
        let unread_count = conversations.iter().filter(|c| c.unread).count();
        Ok(BtnInboxResult {
            max_pages: parsed.max_pages.unwrap_or(1),
            unread_count,
            conversations,
        })
    }

    fn intel_cache_ttl(snap: &BtnIntelSnapshot) -> Duration {
        if snap.errors.is_empty() {
            Duration::from_secs(BTN_INTEL_CACHE_TTL_SECS)
        } else {
            Duration::from_secs(BTN_INTEL_ERROR_CACHE_TTL_SECS)
        }
    }

    /// Aggregate read-only BTN site feeds (`getNews`, `getTVNews`, `getBlog`, `getUserStats`, `getInbox`),
    /// isolating individual method errors so healthy feeds still return while short-circuiting fatal
    /// BTN errors (`-32001..-32004`). Uses non-blocking stale-while-revalidate when a cached snapshot
    /// exists past TTL (spawning at most one background refresh task), and bounds cold fetches cleanly.
    pub async fn fetch_intel_snapshot(&self) -> BtnIntelSnapshot {
        {
            let guard = self.intel_cache.read().await;
            if let Some((cached_at, snap)) = guard.as_ref() {
                if cached_at.elapsed() < Self::intel_cache_ttl(snap) {
                    return snap.clone();
                }
                let stale = snap.clone();
                drop(guard);
                self.spawn_intel_background_refresh();
                return stale;
            }
        }
        let _sf = self.intel_lock.lock().await;
        {
            let guard = self.intel_cache.read().await;
            if let Some((_, snap)) = guard.as_ref() {
                return snap.clone();
            }
        }

        let snap = self.fetch_intel_snapshot_bounded().await;
        *self.intel_cache.write().await = Some((Instant::now(), snap.clone()));
        snap
    }

    fn spawn_intel_background_refresh(&self) {
        if let Ok(owned_guard) = Arc::clone(&self.intel_lock).try_lock_owned() {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let client = self.clone();
                handle.spawn(async move {
                    let _sf = owned_guard;
                    client.refresh_intel_snapshot_into_cache().await;
                });
            }
        }
    }

    async fn refresh_intel_snapshot_into_cache(&self) {
        {
            let guard = self.intel_cache.read().await;
            if let Some((cached_at, snap)) = guard.as_ref() {
                if cached_at.elapsed() < Self::intel_cache_ttl(snap) {
                    return;
                }
            }
        }
        let snap = self.fetch_intel_snapshot_bounded().await;
        *self.intel_cache.write().await = Some((Instant::now(), snap));
    }

    async fn fetch_intel_snapshot_bounded(&self) -> BtnIntelSnapshot {
        match tokio::time::timeout(
            Duration::from_secs(BTN_INTEL_FETCH_TIMEOUT_SECS),
            self.fetch_intel_snapshot_uncached(),
        )
        .await
        {
            Ok(snap) => snap,
            Err(_) => {
                let mut errors = BTreeMap::new();
                errors.insert(
                    "timeout".to_string(),
                    format!("BTN intel snapshot timed out after {BTN_INTEL_FETCH_TIMEOUT_SECS}s"),
                );
                BtnIntelSnapshot {
                    news: Vec::new(),
                    tv_news: Vec::new(),
                    blog: Vec::new(),
                    user_stats: Vec::new(),
                    inbox: BtnInboxResult::default(),
                    errors,
                    fetched_at: Utc::now(),
                }
            }
        }
    }

    async fn fetch_intel_snapshot_uncached(&self) -> BtnIntelSnapshot {
        let mut errors = BTreeMap::new();
        let mut fatal_msg: Option<String> = None;

        let handle_err = |feed: &str,
                          err: BtnRpcCallError,
                          errors: &mut BTreeMap<String, String>,
                          fatal_msg: &mut Option<String>| {
            let short_circuit = err.short_circuits_batch();
            let msg = err.into_monarr_error(&self.indexer_id).to_string();
            errors.insert(feed.to_string(), msg.clone());
            if short_circuit && fatal_msg.is_none() {
                *fatal_msg = Some(msg);
            }
        };

        let news = match self.fetch_post_feed_raw("getNews").await {
            Ok(v) => v,
            Err(e) => {
                handle_err("news", e, &mut errors, &mut fatal_msg);
                Vec::new()
            }
        };
        let tv_news = if let Some(ref fatal) = fatal_msg {
            errors.insert("tv_news".into(), format!("short-circuited: {fatal}"));
            Vec::new()
        } else {
            match self.fetch_post_feed_raw("getTVNews").await {
                Ok(v) => v,
                Err(e) => {
                    handle_err("tv_news", e, &mut errors, &mut fatal_msg);
                    Vec::new()
                }
            }
        };
        let blog = if let Some(ref fatal) = fatal_msg {
            errors.insert("blog".into(), format!("short-circuited: {fatal}"));
            Vec::new()
        } else {
            match self.fetch_post_feed_raw("getBlog").await {
                Ok(v) => v,
                Err(e) => {
                    handle_err("blog", e, &mut errors, &mut fatal_msg);
                    Vec::new()
                }
            }
        };
        let user_stats = if let Some(ref fatal) = fatal_msg {
            errors.insert("user_stats".into(), format!("short-circuited: {fatal}"));
            Vec::new()
        } else {
            match self.get_user_stats_raw().await {
                Ok(v) => v,
                Err(e) => {
                    handle_err("user_stats", e, &mut errors, &mut fatal_msg);
                    Vec::new()
                }
            }
        };
        let inbox = if let Some(ref fatal) = fatal_msg {
            errors.insert("inbox".into(), format!("short-circuited: {fatal}"));
            BtnInboxResult::default()
        } else {
            match self.get_inbox_raw(1).await {
                Ok(v) => v,
                Err(e) => {
                    handle_err("inbox", e, &mut errors, &mut fatal_msg);
                    BtnInboxResult::default()
                }
            }
        };

        BtnIntelSnapshot {
            news,
            tv_news,
            blog,
            user_stats,
            inbox,
            errors,
            fetched_at: Utc::now(),
        }
    }

    fn build_filter_from_query(query: &SearchQuery) -> BtnSearchFilter {
        let mut filter = BtnSearchFilter::default();
        if let Some(tvdb) = query.tvdb_id {
            filter.tvdb = Some(tvdb);
        }
        if let Some(ref imdb) = query.imdb_id {
            let cleaned = imdb.trim().trim_start_matches("tt");
            if !cleaned.is_empty() {
                filter.imdb = Some(cleaned.to_string());
            }
        }
        if query.season_pack == Some(true) {
            filter.category = Some(BtnCategory::Season);
        }
        if let (Some(season), Some(episode)) = (query.season, query.episode) {
            if query.season_pack != Some(true) {
                filter.category = Some(BtnCategory::Episode);
                filter.name = Some(format!("S{season:02}E{episode:02}"));
            } else {
                filter.name = Some(format!("Season {season}"));
            }
        } else if let Some(season) = query.season {
            filter.category = Some(BtnCategory::Season);
            filter.name = Some(format!("Season {season}"));
        } else if let Some(air_date) = query.air_date {
            filter.category = Some(BtnCategory::Episode);
            filter.name = Some(air_date.format("%Y.%m.%d").to_string());
        }
        if let Some(ref text) = query.text {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                let escaped = escape_btn_like(trimmed);
                if filter.tvdb.is_none() && filter.imdb.is_none() {
                    filter.series = Some(escaped);
                } else if filter.release.is_none() && filter.name.is_none() {
                    filter.release = Some(escaped);
                }
            }
        }
        filter
    }

    fn series_fallback_target(
        query: &SearchQuery,
        intent: IndexerSearchIntent,
        filter: &BtnSearchFilter,
    ) -> Option<(i32, Option<i32>)> {
        let season = i32::try_from(query.season.filter(|&n| n > 0)?).ok()?;
        let episode = match query.episode {
            Some(0) => return None,
            Some(n) => Some(i32::try_from(n).ok()?),
            None => None,
        };
        let has_series_id = filter.tvdb.is_some_and(|id| id > 0)
            || filter
                .imdb
                .as_deref()
                .and_then(|id| id.parse::<u64>().ok())
                .is_some_and(|id| id > 0);
        if !matches!(
            intent,
            IndexerSearchIntent::Interactive | IndexerSearchIntent::BacklogHunt
        ) || query.kind != Some(MediaKind::Tv)
            || !has_series_id
            || query.season_pack == Some(false)
            || (query.season_pack == Some(true) && episode.is_some())
            || query.air_date.is_some()
            || query.absolute_episode.is_some()
        {
            return None;
        }
        // Sonarr also supplies "Series SxxExx" alongside an IMDb lookup.
        // Leave other explicit search text scoped to the original request.
        if let Some(text) = query.text.as_deref().map(str::trim) {
            let suffix = match episode {
                Some(n) => format!(" S{season:02}E{n:02}"),
                None => format!(" S{season:02}"),
            };
            if !text.is_empty() && !text.ends_with(&suffix) {
                return None;
            }
        }
        Some((season, episode))
    }

    fn matches_series_ids(filter: &BtnSearchFilter, torrent: &BtnTorrent) -> bool {
        if filter
            .tvdb
            .zip(torrent.tvdb_id)
            .is_some_and(|(a, b)| a != b)
        {
            return false;
        }
        filter
            .imdb
            .as_deref()
            .zip(torrent.imdb_id.as_deref())
            .is_none_or(|(a, b)| {
                a.trim_start_matches('0') == b.trim_start_matches("tt").trim_start_matches('0')
            })
    }

    fn matches_series_fallback(torrent: &BtnTorrent, season: i32, episode: Option<i32>) -> bool {
        let name = if torrent.release_name.trim().is_empty() {
            &torrent.group_name
        } else {
            &torrent.release_name
        };
        let parsed = monarr_scoring::parse_episode_title(name);
        if parsed.season_numbers != [season] || parsed.is_split_episode {
            return false;
        }
        let category = torrent.category.trim();
        if parsed.full_season {
            return category.is_empty() || category.eq_ignore_ascii_case("Season");
        }
        // Return only explicit adjacent pairs. The normal domain checks
        // still decide whether both belong to this series and are wanted.
        matches!(parsed.episode_numbers.as_slice(), [a, b]
            if *a > 0 && *b == *a + 1 && episode.is_none_or(|n| n == *a || n == *b))
            && (category.is_empty() || category.eq_ignore_ascii_case("Episode"))
    }

    fn map_torrent_to_candidate(
        &self,
        key_id: &str,
        t: &BtnTorrent,
        scoped_tvdb: Option<u64>,
        series_fallback: bool,
    ) -> ReleaseCandidate {
        let id = t
            .torrent_id
            .or(t.group_id)
            .map(|n| n.to_string())
            .unwrap_or_else(|| key_id.to_string());
        let title = if !t.release_name.trim().is_empty() {
            t.release_name.clone()
        } else if !t.group_name.trim().is_empty() {
            format!("{} - {}", t.series, t.group_name)
        } else {
            t.series.clone()
        };
        let mut extra = BTreeMap::new();
        if !t.series.trim().is_empty() {
            extra.insert("btn_series".to_string(), t.series.clone());
        }
        if series_fallback {
            extra.insert("btn_series_fallback".to_string(), "true".to_string());
        }
        if t.tvdb_id.is_none() && scoped_tvdb.is_some() {
            extra.insert("btn_inferred_tvdb".to_string(), "true".to_string());
        }
        if !t.origin.is_empty() {
            extra.insert("origin".to_string(), t.origin.clone());
        }
        if !t.category.is_empty() {
            extra.insert("category".to_string(), t.category.clone());
        }
        if !t.container.is_empty() {
            extra.insert("container".to_string(), t.container.clone());
        }
        if !t.codec.is_empty() {
            extra.insert("codec".to_string(), t.codec.clone());
        }
        if !t.source.is_empty() {
            extra.insert("source".to_string(), t.source.clone());
        }
        if !t.resolution.is_empty() {
            extra.insert("resolution".to_string(), t.resolution.clone());
        }
        let published_at = t.time.and_then(|ts| DateTime::from_timestamp(ts, 0));
        ReleaseCandidate {
            id,
            indexer_id: self.indexer_id.clone(),
            indexer_name: self.indexer_name.clone(),
            title,
            download_url: t.download_url.expose_secret().to_string(),
            info_hash: t.info_hash.as_ref().map(|h| h.to_ascii_lowercase()),
            size_bytes: t.size,
            seeders: t.seeders,
            leechers: t.leechers,
            is_freeleech: true,
            download_volume_factor: 0.0,
            upload_volume_factor: 1.0,
            published_at,
            categories: vec![5000],
            imdb_id: t.imdb_id.clone(),
            tmdb_id: None,
            tvdb_id: t.tvdb_id.or(scoped_tvdb),
            protocol: "torrent".to_string(),
            extra,
        }
    }

    pub async fn search_with_intent(
        &self,
        query: &SearchQuery,
        intent: IndexerSearchIntent,
    ) -> Result<Vec<ReleaseCandidate>> {
        let filter = Self::build_filter_from_query(query);
        let limit = query.limit.unwrap_or(50).clamp(1, 250);
        let mut resp = self.get_torrents(&filter, limit, 0, intent).await?;
        let mut series_fallback = false;
        // BTN's exact group-name lookup can miss bundles (S01E01E02) and
        // episodes retired into packs. Use one cached page per series, shared
        // across episode numbers and caller limits, within the two-call burst.
        if resp.results == 0 && resp.torrents.is_empty() {
            if let Some((season, episode)) = Self::series_fallback_target(query, intent, &filter) {
                const PAGE_SIZE: usize = 250;
                let mut series = BtnSearchFilter {
                    tvdb: filter.tvdb,
                    imdb: filter.imdb.clone(),
                    ..Default::default()
                };
                resp = self.get_torrents(&series, PAGE_SIZE, 0, intent).await?;
                let truncated =
                    resp.results > resp.torrents.len() as u64 || resp.torrents.len() == PAGE_SIZE;
                resp.torrents.retain(|_, t| {
                    Self::matches_series_ids(&series, t)
                        && Self::matches_series_fallback(t, season, episode)
                });
                if !resp.torrents.is_empty() {
                    series_fallback = true;
                    tracing::info!(
                        indexer = %self.indexer_id, season, episode,
                        matches = resp.torrents.len(), truncated,
                        "BTN series fallback found matching releases"
                    );
                } else if truncated && episode.is_some() {
                    // An older pack may be beyond the page. A gate deferral
                    // propagates so the next attempt can reuse both cached calls.
                    series.category = Some(BtnCategory::Season);
                    series.name = Some(format!("Season {season}"));
                    resp = self.get_torrents(&series, limit, 0, intent).await?;
                }
            }
        }
        let mut out: Vec<ReleaseCandidate> = resp
            .torrents
            .iter()
            .filter(|(_, t)| Self::matches_series_ids(&filter, t))
            .map(|(k, t)| {
                self.map_torrent_to_candidate(
                    k,
                    t,
                    filter.tvdb.filter(|&id| id > 0),
                    series_fallback,
                )
            })
            .collect();
        out.sort_by(|a, b| {
            b.seeders
                .cmp(&a.seeders)
                .then_with(|| a.title.cmp(&b.title))
        });
        out.truncate(limit);
        Ok(out)
    }
}

#[async_trait]
impl IndexerClient for BtnJsonRpcClient {
    fn id(&self) -> &str {
        &self.indexer_id
    }

    fn name(&self) -> &str {
        &self.indexer_name
    }

    fn kind_label(&self) -> &'static str {
        "btn_json_rpc"
    }

    async fn search(&self, query: &SearchQuery) -> Result<Vec<ReleaseCandidate>> {
        self.search_with_intent(query, IndexerSearchIntent::Interactive)
            .await
    }

    async fn test_connection(&self) -> Result<String> {
        // A user-initiated test must spend the normal quota and bypass cached userInfo.
        let info: BtnUserInfo = self
            .call_typed("userInfo", Vec::new(), IndexerSearchIntent::Interactive)
            .await?;
        self.remember_profile(&info);
        if info.user_id.is_none() && info.username.is_empty() && info.class.is_empty() {
            return Err(MonarrError::Indexer {
                indexer: self.indexer_id.clone(),
                message: "BTN did not return account information".into(),
            });
        }
        Ok(format!(
            "BTN JSON-RPC v1 OK (class: {}, lumens: {})",
            if info.class.is_empty() {
                "Member"
            } else {
                &info.class
            },
            info.lumens.or(info.bonus).unwrap_or(0)
        ))
    }

    async fn resolve_torrent_download(&self, torrent_id: &str) -> Result<ResolvedDownloadSpec> {
        let tid = torrent_id
            .trim()
            .parse::<u64>()
            .ok()
            .filter(|&id| id > 0)
            .ok_or_else(|| MonarrError::Indexer {
                indexer: self.indexer_id.clone(),
                message: format!("invalid BTN torrent_id '{torrent_id}'"),
            })?;
        let filter = BtnSearchFilter {
            id: Some(tid),
            ..Default::default()
        };
        let resp = self
            .get_torrents(&filter, 1, 0, IndexerSearchIntent::RacerAnnounce)
            .await?;
        let (_, torrent) = resp
            .torrents
            .into_iter()
            .next()
            .ok_or_else(|| MonarrError::NotFound(format!("BTN torrent_id {tid} not found")))?;
        assert_safe_btn_download_url(torrent.download_url.expose_secret())?;
        Ok(ResolvedDownloadSpec {
            url: torrent.download_url,
            headers: Vec::new(),
            no_proxy: true,
        })
    }
}

#[async_trait]
impl BtnTorrentIdResolver for BtnJsonRpcClient {
    async fn resolve_btn_torrent_id(&self, torrent_id: &str) -> Result<IrcResolvedDownloadSpec> {
        let spec = self.resolve_torrent_download(torrent_id).await?;
        assert_safe_btn_download_url(spec.url.expose_secret())?;
        Ok(IrcResolvedDownloadSpec {
            indexer_id: Some(self.indexer_id.clone()),
            tracker_key: "btn".to_string(),
            download_url: spec.url,
            extra_headers: spec.headers,
            no_proxy: spec.no_proxy,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{routing::post, Json, Router};
    use monarr_core::config::IndexerKind;
    use std::sync::atomic::AtomicUsize;
    use tokio::net::TcpListener;

    fn test_cfg(url: String) -> IndexerConfig {
        IndexerConfig {
            id: "btn-rpc".into(),
            name: "BTN".into(),
            kind: IndexerKind::Torznab,
            url,
            api_key: Some(SecretString::new("btn_secret_api_key_0123456789")),
            enabled: true,
            requests_per_minute: 2,
            burst: 2,
            priority: 10,
            categories: vec![5000],
            max_queries_per_hour: Some(150),
            interactive_reserve: Some(30),
            hunt_enabled: true,
            ignore_env_proxy: Some(true),
            ..Default::default()
        }
    }

    #[test]
    fn helpers_parse_btn_edge_cases_and_redact_secrets() {
        assert_eq!(escape_btn_like(r"100%_Show\Name"), r"100\%\_Show\\Name");
        assert_eq!(parse_btn_ratio("--"), None);
        assert_eq!(parse_btn_ratio("-0.00"), Some(0.0));
        assert_eq!(parse_btn_ratio("3.25"), Some(3.25));
        assert_eq!(parse_btn_snatch_time("0000-00-00 00:00:00"), None);
        let ts = parse_btn_snatch_time("2025-02-14 08:30:00").unwrap();
        assert_eq!(
            ts.format("%Y-%m-%d %H:%M:%S").to_string(),
            "2025-02-14 08:30:00"
        );

        let info: BtnUserInfo = serde_json::from_value(serde_json::json!({
            "UserID": "42",
            "Username": "secret_user_name",
            "Email": "secret_user@example.com",
            "Class": "Master",
            "Ratio": "--",
            "Lumens": 12345
        }))
        .unwrap();
        let dbg = format!("{info:?}");
        assert!(!dbg.contains("secret_user_name"));
        assert!(!dbg.contains("secret_user@example.com"));
        assert_eq!(info.ratio, None);
    }

    #[tokio::test]
    async fn json_rpc_10_validates_payload_handles_errors_omitted_torrents_and_caches() {
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_c = Arc::clone(&calls);

        let app = Router::new().route(
            "/",
            post(move |Json(body): Json<serde_json::Value>| {
                let c = Arc::clone(&calls_c);
                async move {
                    c.fetch_add(1, Ordering::Relaxed);
                    // JSON-RPC 1.0 must NOT send "jsonrpc" and MUST send non-empty "id".
                    assert!(body.get("jsonrpc").is_none());
                    assert!(body
                        .get("id")
                        .and_then(|v| v.as_str())
                        .is_some_and(|s| !s.is_empty()));
                    let method = body.get("method").and_then(|v| v.as_str()).unwrap_or("");
                    match method {
                        "getTorrents" => {
                            let filter = body.pointer("/params/1").cloned().unwrap_or_default();
                            if filter["tvdb"] == 123456 {
                                assert_eq!(body["params"][3], 0);
                                if filter["category"] == "Episode" {
                                    assert_eq!(body["params"][2], 7);
                                    assert_eq!(filter["name"], "S04E05");
                                    return Json(serde_json::json!({
                                        "id": body["id"], "result": { "results": "0" }, "error": null
                                    }));
                                }
                                assert_eq!(body["params"][2], 250);
                                assert_eq!(filter, serde_json::json!({"tvdb": 123456}));
                                return Json(serde_json::json!({
                                    "id": body["id"],
                                    "result": { "results": 1, "torrents": { "999002": {
                                        "TvdbID": "123456", "Category": "Season",
                                        "GroupName": "Season 4",
                                        "ReleaseName": "Example.Show.S04.1080p.WEB-DL"
                                    }}},
                                    "error": null
                                }));
                            }
                            if filter.get("series").and_then(|v| v.as_str()) == Some("EmptyShow") {
                                return Json(serde_json::json!({
                                    "id": body["id"],
                                    "result": { "results": "0" },
                                    "error": null
                                }));
                            }
                            if filter.get("series").and_then(|v| v.as_str()) == Some("UnapprovedIp")
                            {
                                return Json(serde_json::json!({
                                    "id": body["id"],
                                    "result": null,
                                    "error": { "code": -32004, "message": "Invalid IP Address" }
                                }));
                            }
                            if filter.get("series").and_then(|v| v.as_str()) == Some("RateLimited")
                                || filter["imdb"] == "1234567"
                            {
                                return Json(serde_json::json!({
                                    "id": body["id"],
                                    "result": null,
                                    "error": { "code": -32002, "message": "Call Limit Exceeded" }
                                }));
                            }
                            Json(serde_json::json!({
                                "id": body["id"],
                                "result": {
                                    "results": "1",
                                    "torrents": {
                                        "999001": {
                                            "GroupID": "555",
                                            "TorrentID": 999001,
                                            "Series": "Severance",
                                            "TvdbID": "371980",
                                            "ReleaseName": "Severance.S02E01.2160p.ATVP.WEB-DL.DDP5.1.H.265-NTb",
                                            "GroupName": "NTb",
                                            "Category": "Episode",
                                            "Origin": "Internal",
                                            "Container": "MKV",
                                            "Codec": "H.265",
                                            "Source": "WEB-DL",
                                            "Resolution": "2160p",
                                            "Size": "4500000000",
                                            "Seeders": "88",
                                            "Leechers": 2,
                                            "Time": "1737000000",
                                            "DownloadURL": "https://broadcasthe.net/torrents.php?action=download&id=999001&authkey=abc&torrent_pass=xyz"
                                        }
                                    }
                                },
                                "error": null
                            }))
                        }
                        "userInfo" => Json(serde_json::json!({
                            "id": body["id"],
                            "result": {
                                "UserID": 7,
                                "Username": "member",
                                "Email": "member@example.com",
                                "Class": "Guru",
                                "Ratio": "-0.00",
                                "Lumens": "999"
                            },
                            "error": null
                        })),
                        "getUserSnatchlist" => Json(serde_json::json!({
                            "id": body["id"],
                            "result": {
                                "results": "1",
                                "torrents": {
                                    "888123": {
                                        "TorrentID": "888123",
                                        "Downloaded": "4500000000",
                                        "Uploaded": "9000000000",
                                        "Ratio": "2.00",
                                        "SeedTime": "172800",
                                        "IsSeeding": "1",
                                        "SnatchTime": "2025-02-14 08:30:00",
                                        "TorrentInfo": {
                                            "Series": "Severance",
                                            "GroupName": "NTb",
                                            "Resolution": "2160p"
                                        }
                                    }
                                }
                            },
                            "error": null
                        })),
                        _ => Json(serde_json::json!({
                            "id": body["id"],
                            "result": null,
                            "error": { "code": -32601, "message": "Method not found" }
                        })),
                    }
                }
            }),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let client = BtnJsonRpcClient::from_config(&test_cfg(format!("http://{addr}/"))).unwrap();

        // 1. Omitted `torrents` field parses as empty cleanly.
        let empty = client
            .get_torrents(
                &BtnSearchFilter {
                    series: Some("EmptyShow".into()),
                    ..Default::default()
                },
                50,
                0,
                IndexerSearchIntent::Interactive,
            )
            .await
            .unwrap();
        assert_eq!(empty.results, 0);
        assert!(empty.torrents.is_empty());

        // 2. -32004 returns non-retryable Policy error.
        let ip_err = client
            .get_torrents(
                &BtnSearchFilter {
                    series: Some("UnapprovedIp".into()),
                    ..Default::default()
                },
                50,
                0,
                IndexerSearchIntent::Interactive,
            )
            .await
            .unwrap_err();
        assert!(matches!(ip_err, MonarrError::Policy(_)));
        assert!(crate::is_permanent_auth_error(&ip_err.to_string()));

        // 3. -32002 returns Indexer rate-limit error.
        let rate_err = client
            .get_torrents(
                &BtnSearchFilter {
                    series: Some("RateLimited".into()),
                    ..Default::default()
                },
                50,
                0,
                IndexerSearchIntent::Interactive,
            )
            .await
            .unwrap_err();
        assert!(matches!(rate_err, MonarrError::Indexer { .. }));
        assert!(!crate::is_permanent_auth_error(&rate_err.to_string()));

        // 4. Search maps string/int fields + caches repeated calls.
        let before = calls.load(Ordering::Relaxed);
        let q = SearchQuery {
            kind: Some(MediaKind::Tv),
            tvdb_id: Some(371980),
            season: Some(2),
            episode: Some(1),
            ..Default::default()
        };
        let first = client.search(&q).await.unwrap();
        let second = client.search(&q).await.unwrap();
        assert_eq!(calls.load(Ordering::Relaxed), before + 1);
        assert_eq!(first.len(), 1);
        assert_eq!(second.len(), 1);
        assert_eq!(first[0].seeders, Some(88));
        assert!(first[0].is_freeleech);
        assert_eq!(
            first[0].extra.get("origin").map(String::as_str),
            Some("Internal")
        );

        // An empty episode can fall back to the same season, with both requests cached.
        let before = calls.load(Ordering::Relaxed);
        let mut missing = SearchQuery {
            kind: Some(MediaKind::Tv),
            tvdb_id: Some(123456),
            season: Some(4),
            episode: Some(5),
            limit: Some(7),
            ..Default::default()
        };
        for intent in [
            IndexerSearchIntent::Interactive,
            IndexerSearchIntent::BacklogHunt,
        ] {
            let rows = client.search_with_intent(&missing, intent).await.unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].title, "Example.Show.S04.1080p.WEB-DL");
            assert_eq!(rows[0].extra["category"], "Season");
        }
        missing.season_pack = Some(false);
        assert!(client.search(&missing).await.unwrap().is_empty());
        assert_eq!(calls.load(Ordering::Relaxed), before + 2);

        let limited = SearchQuery {
            tvdb_id: None,
            imdb_id: Some("tt1234567".into()),
            season_pack: None,
            ..missing
        };
        assert!(matches!(
            client.search(&limited).await,
            Err(MonarrError::Indexer { .. })
        ));
        assert_eq!(calls.load(Ordering::Relaxed), before + 3);

        // 5. test_connection works without exposing PII.
        let msg = client.test_connection().await.unwrap();
        assert!(msg.contains("Guru"));
        assert!(!msg.contains("member@example.com"));

        // 6. get_user_snatchlist parses snatch rows cleanly.
        let snatch = client.get_user_snatchlist(50, 0).await.unwrap();
        assert_eq!(snatch.results, 1);
        let row = snatch.torrents.get("888123").unwrap();
        assert_eq!(row.torrent_id, Some(888123));
        assert_eq!(row.ratio, Some(2.0));
        assert_eq!(row.seedtime, 172800);
        assert_eq!(
            row.torrent_info.as_ref().map(|t| t.series.as_str()),
            Some("Severance")
        );
    }

    #[tokio::test]
    async fn series_fallback_finds_pairs_and_paces_truncated_pack_searches() -> Result<()> {
        use serde_json::{json, Value};

        let app = Router::new().route("/", post(|Json(body): Json<Value>| async move {
            let filter = &body["params"][1];
            let result = if filter["category"] == "Episode" {
                json!({"results": 0})
            } else if filter["tvdb"] == 123456 {
                if filter["category"] == "Season" {
                    assert_eq!(filter["name"], "Season 5");
                    json!({"results": 0})
                } else {
                    assert_eq!(filter, &json!({"tvdb": 123456}));
                    assert_eq!(body["params"][2], 250);
                    json!({"results": 9, "torrents": {
                        "1": {"ReleaseName": "Example.S05E21E22.720p", "Category": "Episode",
                              "Series": "Example", "Seeders": 9},
                        "2": {"ReleaseName": "Example.S05E21-E22.1080p", "TVDBID": "123456", "Seeders": 2},
                        "3": {"ReleaseName": "Example.S05E19E20.720p"},
                        "4": {"ReleaseName": "Example.S05E21E22E23.720p"},
                        "5": {"ReleaseName": "Example.S04E21E22.720p"},
                        "6": {"ReleaseName": "Example.S05E21E23.720p"},
                        "7": {"ReleaseName": "Other.S05E21E22.720p", "TvdbID": 333333},
                        "8": {"ReleaseName": "Example.S05E21E22.720p", "Category": "Season"},
                        "9": {"ReleaseName": "Example.S05E21.720p"}
                    }})
                }
            } else if filter["category"] == "Season" {
                assert_eq!(filter, &json!({"imdb": "0123456", "category":"Season", "name":"Season 1"}));
                json!({"results": 1, "torrents": {
                    "10": {"ReleaseName":"Another.Show.S01.720p", "Category":"Season", "ImdbID":123456}
                }})
            } else {
                assert_eq!(filter, &json!({"imdb": "0123456"}));
                json!({"results": 300, "torrents": {
                    "11": {"ReleaseName":"Other.Show.S01E01E02.720p", "ImdbID": 654321}
                }})
            };
            Json(json!({"id":body["id"], "result":result, "error":null}))
        }));
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let mut cfg = test_cfg(format!("http://{}/", listener.local_addr()?));
        cfg.kind = IndexerKind::BtnJsonRpc;
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let clock = Arc::new(crate::ControllableIndexerClock::new(Utc::now()));
        let hub = crate::IndexerHub::from_configs_with_clock(
            &[cfg],
            monarr_db::Database::open_in_memory()?,
            monarr_core::EventBus::default(),
            clock.clone(),
        )?;
        let mut query = SearchQuery {
            kind: Some(MediaKind::Tv),
            tvdb_id: Some(123456),
            season: Some(5),
            episode: Some(21),
            ..Default::default()
        };
        let hunt = IndexerSearchIntent::BacklogHunt;
        let first = hub.search_with_intent(&query, hunt).await;
        assert!(first.errors.is_empty(), "{:?}", first.errors);
        assert_eq!(
            first
                .results
                .iter()
                .map(|r| r.id.as_str())
                .collect::<Vec<_>>(),
            ["1", "2"]
        );
        assert_eq!(first.results[0].tvdb_id, Some(123456));
        assert_eq!(first.results[0].extra["btn_series"], "Example");
        assert_eq!(first.results[0].extra["btn_inferred_tvdb"], "true");
        assert_eq!(first.results[1].extra["btn_series_fallback"], "true");
        assert!(!first.results[1].extra.contains_key("btn_inferred_tvdb"));
        assert_eq!(hub.remaining_hourly_quota("btn-rpc").await, Some(148));

        // Either member, and a season-only query, reuse the same series page.
        clock.advance_secs(30);
        query.episode = Some(22);
        query.limit = Some(1);
        let second = hub
            .search_with_intent(&query, IndexerSearchIntent::Interactive)
            .await;
        assert_eq!(second.results.len(), 1);
        assert_eq!(second.results[0].id, "1");
        clock.advance_secs(30);
        query.episode = None;
        query.limit = None;
        query.season_pack = Some(true);
        let season = hub.search_with_intent(&query, hunt).await;
        assert_eq!(season.results.len(), 3);
        assert_eq!(hub.remaining_hourly_quota("btn-rpc").await, Some(146));

        // A large series needs an older pack. The third send must defer,
        // then succeed using just one token after the gate reopens.
        clock.advance_secs(60);
        let old = SearchQuery {
            kind: Some(MediaKind::Tv),
            imdb_id: Some("tt0123456".into()),
            text: Some("Another Show S01E02".into()),
            season: Some(1),
            episode: Some(2),
            ..Default::default()
        };
        let deferred = hub.search_with_intent(&old, hunt).await;
        assert!(deferred.errors.contains_key("btn-rpc"));
        assert_eq!(hub.remaining_hourly_quota("btn-rpc").await, Some(144));
        clock.advance_secs(30);
        let pack = hub.search_with_intent(&old, hunt).await;
        assert!(pack.errors.is_empty(), "{:?}", pack.errors);
        assert_eq!(pack.results.len(), 1);
        assert_eq!(pack.results[0].id, "10");
        assert!(!pack.results[0].extra.contains_key("btn_series_fallback"));
        assert_eq!(hub.remaining_hourly_quota("btn-rpc").await, Some(143));
        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn series_discovery_and_batched_hash_lookup_respect_btn_protocol() {
        assert_eq!(
            validate_sha1_infohash("  AABBCCDDEEFF00112233445566778899AABBCCDD  ").as_deref(),
            Some("aabbccddeeff00112233445566778899aabbccdd")
        );
        assert_eq!(
            validate_sha1_infohash("%aabbccddeeff00112233445566778899aabbccdd"),
            None
        );
        assert_eq!(validate_sha1_infohash("tooshort"), None);

        let calls = Arc::new(AtomicUsize::new(0));
        let calls_c = Arc::clone(&calls);

        let app = Router::new().route(
            "/",
            post(move |Json(body): Json<serde_json::Value>| {
                let c = Arc::clone(&calls_c);
                async move {
                    c.fetch_add(1, Ordering::Relaxed);
                    let method = body.get("method").and_then(|v| v.as_str()).unwrap_or("");
                    match method {
                        "getNewSeries" => Json(serde_json::json!({
                            "id": body["id"],
                            "result": {
                                "series": {
                                    "1001": {
                                        "Name": "Severance",
                                        "Banner": "https://cdn.example/banner.jpg",
                                        "ID": 1001
                                    }
                                }
                            },
                            "error": null
                        })),
                        "getSeriesById" => {
                            let sid = body.pointer("/params/1").and_then(|v| v.as_u64()).unwrap_or(0);
                            if sid == 999999 {
                                return Json(serde_json::json!({
                                    "id": body["id"],
                                    "result": null,
                                    "error": { "code": 1002, "message": "Series not found" }
                                }));
                            }
                            Json(serde_json::json!({
                                "id": body["id"],
                                "result": {
                                    "id": "1001",
                                    "name": "Severance",
                                    "group_count": "2",
                                    "torrent_count": "44",
                                    "seeders": "512",
                                    "tvdb_id": "371980",
                                    "status": "Continuing",
                                    "imdb_id": "11280740"
                                },
                                "error": null
                            }))
                        }
                        "getTorrents" => {
                            let hashes = body
                                .pointer("/params/1/hash")
                                .and_then(|v| v.as_array())
                                .cloned()
                                .unwrap_or_default();
                            assert!(hashes.len() <= 25);
                            let first_hash = hashes[0].as_str().unwrap_or_default().to_string();
                            let tid = if hashes.len() == 25 { "777001" } else { "777002" };
                            Json(serde_json::json!({
                                "id": body["id"],
                                "result": {
                                    "results": "1",
                                    "torrents": {
                                        first_hash.clone(): {
                                            "TorrentID": tid,
                                            "Series": "Old.Show",
                                            "ReleaseName": "Old.Show.S01E01.1080p-NTb",
                                            "Origin": "Internal",
                                            "Size": "2000000000",
                                            "Seeders": "15",
                                            "InfoHash": first_hash.to_ascii_uppercase(),
                                            "DownloadURL": format!("https://broadcasthe.net/torrents.php?action=download&id={tid}&authkey=k&torrent_pass=p")
                                        }
                                    }
                                },
                                "error": null
                            }))
                        }
                        _ => Json(serde_json::json!({
                            "id": body["id"],
                            "result": null,
                            "error": { "code": -32601, "message": "Method not found" }
                        })),
                    }
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let client = BtnJsonRpcClient::from_config(&test_cfg(format!("http://{addr}/"))).unwrap();

        let ns = client.get_new_series().await.unwrap();
        assert_eq!(ns.series.get("1001").map(|s| s.id), Some(1001));

        let detail = client.get_series_by_id(1001).await.unwrap().unwrap();
        assert_eq!(detail.tvdb_id, Some(371980));
        assert_eq!(detail.imdb_id.as_deref(), Some("tt11280740"));
        assert_eq!(detail.seeders, 512);

        let missing = client.get_series_by_id(999999).await.unwrap();
        assert!(missing.is_none(), "error 1002 must map to Ok(None)");

        // 26 distinct valid hashes + 1 invalid wildcard string -> 2 batched RPC calls (25 + 1)
        let mut hashes: Vec<String> = (0..26).map(|i| format!("{i:040x}")).collect();
        hashes.push("%wildcard_injection".into());
        let before = calls.load(Ordering::Relaxed);
        let matched = client
            .get_torrents_by_hashes(&hashes, IndexerSearchIntent::BacklogHunt)
            .await
            .unwrap();
        assert_eq!(calls.load(Ordering::Relaxed), before + 2);
        assert_eq!(matched.len(), 2);
    }

    #[tokio::test]
    async fn intel_snapshot_parses_news_tvnews_blog_stats_and_redacted_inbox() {
        let app = Router::new().route(
            "/",
            post(move |Json(body): Json<serde_json::Value>| async move {
                let method = body.get("method").and_then(|v| v.as_str()).unwrap_or("");
                match method {
                    "getNews" => Json(serde_json::json!({
                        "id": body["id"],
                        "result": {
                            "50": {
                                "Title": "Tracker Maintenance",
                                "Body": "[b]Notice[/b]: rebooting https://example.test/dl?authkey=secret_ak <br>done.",
                                "Time": 1737000500,
                                "Author": "Staff"
                            }
                        },
                        "error": null
                    })),
                    "getTVNews" => Json(serde_json::json!({
                        "id": body["id"],
                        "result": {
                            "12": {
                                "Title": "Season Renewals",
                                "Body": "Renewed for S03",
                                "Time": 1737000100,
                                "Author": null
                            }
                        },
                        "error": null
                    })),
                    "getBlog" => Json(serde_json::json!({
                        "id": body["id"],
                        "result": [],
                        "error": null
                    })),
                    "getUserStats" => Json(serde_json::json!({
                        "id": body["id"],
                        "result": {
                            "results": {
                                "Master": [[1700000000000i64, 1200], [1700086400000i64, 1250]],
                                "Member": [[1700086400000i64, 5000]]
                            }
                        },
                        "error": null
                    })),
                    "getInbox" => Json(serde_json::json!({
                        "id": body["id"],
                        "result": {
                            "results": [
                                {
                                    "ID": "901",
                                    "Subject": "Notice: New API IP Approved",
                                    "Unread": "1",
                                    "Sticky": "0",
                                    "UserID": null,
                                    "Username": "secret_staff_sender",
                                    "Date": "1737000900"
                                }
                            ],
                            "MaxPages": 2
                        },
                        "error": null
                    })),
                    _ => Json(serde_json::json!({
                        "id": body["id"],
                        "result": null,
                        "error": { "code": -32601, "message": "Method not found" }
                    })),
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let client = BtnJsonRpcClient::from_config(&test_cfg(format!("http://{addr}/"))).unwrap();
        let snap = client.fetch_intel_snapshot().await;
        assert!(snap.errors.is_empty(), "errors: {:?}", snap.errors);
        assert_eq!(snap.news.len(), 1);
        assert!(snap.news[0].excerpt.contains("[REDACTED_TOKEN]"));
        assert!(!snap.news[0].excerpt.contains("secret_ak"));
        assert!(!snap.news[0].excerpt.contains("[b]"));
        assert_eq!(snap.tv_news.len(), 1);
        assert!(snap.blog.is_empty());
        assert_eq!(snap.user_stats.len(), 2);
        assert_eq!(snap.user_stats[0].class, "Master");
        assert_eq!(snap.user_stats[0].count, 1250);
        assert_eq!(snap.inbox.max_pages, 2);
        assert_eq!(snap.inbox.unread_count, 1);
        assert!(snap.inbox.conversations[0].is_system_notice);

        let serialized = serde_json::to_string(&snap).unwrap();
        assert!(!serialized.contains("secret_staff_sender"));
    }

    #[tokio::test]
    async fn get_inbox_empty_max_pages_zero_and_rejects_other_code_zero_errors() {
        let app = Router::new().route(
            "/",
            post(move |Json(body): Json<serde_json::Value>| async move {
                let page = body
                    .pointer("/params/1")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(1);
                match page {
                    1 => Json(serde_json::json!({
                        "id": body["id"],
                        "result": null,
                        "error": { "code": 0, "message": "Max Pages: 0" }
                    })),
                    2 => Json(serde_json::json!({
                        "id": body["id"],
                        "result": null,
                        "error": { "code": 0, "message": "Access denied" }
                    })),
                    3 => Json(serde_json::json!({
                        "id": body["id"],
                        "result": null,
                        "error": { "code": 0, "message": "ERROR 400" }
                    })),
                    4 => Json(serde_json::json!({
                        "id": body["id"],
                        "result": { "results": null, "MaxPages": 0 },
                        "error": null
                    })),
                    _ => Json(serde_json::json!({
                        "id": body["id"],
                        "result": { "results": {}, "MaxPages": 0 },
                        "error": null
                    })),
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let client = BtnJsonRpcClient::from_config(&test_cfg(format!("http://{addr}/"))).unwrap();

        let empty = client.get_inbox(1).await.unwrap();
        assert_eq!(empty.max_pages, 0);
        assert_eq!(empty.unread_count, 0);
        assert!(empty.conversations.is_empty());

        let err_denied = client.get_inbox(2).await.unwrap_err();
        assert!(err_denied.to_string().contains("Access denied"));

        let err_400 = client.get_inbox(3).await.unwrap_err();
        assert!(err_400.to_string().contains("ERROR 400"));

        let null_results = client.get_inbox(4).await.unwrap();
        assert!(null_results.conversations.is_empty());

        let empty_map_results = client.get_inbox(5).await.unwrap();
        assert!(empty_map_results.conversations.is_empty());
    }

    #[tokio::test]
    async fn call_typed_checks_error_before_falsy_result() {
        let app = Router::new().route(
            "/",
            post(move |Json(body): Json<serde_json::Value>| async move {
                Json(serde_json::json!({
                    "id": body["id"],
                    "result": false,
                    "error": { "code": -32002, "message": "Call Limit Exceeded" }
                }))
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let client = BtnJsonRpcClient::from_config(&test_cfg(format!("http://{addr}/"))).unwrap();
        let err = client.get_news().await.unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("-32002") && msg.contains("Call Limit Exceeded"),
            "got: {msg}"
        );
    }

    #[tokio::test]
    async fn fetch_intel_snapshot_short_circuits_fatal_errors_and_caps_error_ttl() {
        use std::sync::atomic::AtomicUsize;
        let call_count = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&call_count);

        let app = Router::new().route(
            "/",
            post(move |Json(body): Json<serde_json::Value>| {
                let counter = Arc::clone(&counter);
                async move {
                    counter.fetch_add(1, Ordering::SeqCst);
                    Json(serde_json::json!({
                        "id": body["id"],
                        "result": null,
                        "error": { "code": -32002, "message": "Call Limit Exceeded" }
                    }))
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let client = BtnJsonRpcClient::from_config(&test_cfg(format!("http://{addr}/"))).unwrap();
        let snap = client.fetch_intel_snapshot().await;
        assert_eq!(
            call_count.load(Ordering::SeqCst),
            1,
            "fatal error must short-circuit remaining calls"
        );
        assert_eq!(snap.errors.len(), 5);
        assert_eq!(
            BtnJsonRpcClient::intel_cache_ttl(&snap),
            Duration::from_secs(BTN_INTEL_ERROR_CACHE_TTL_SECS)
        );
    }

    #[tokio::test]
    async fn fetch_intel_snapshot_short_circuits_local_rate_limit() {
        use std::sync::atomic::AtomicUsize;
        let call_count = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&call_count);

        let app = Router::new().route(
            "/",
            post(move |Json(body): Json<serde_json::Value>| {
                let counter = Arc::clone(&counter);
                async move {
                    counter.fetch_add(1, Ordering::SeqCst);
                    Json(serde_json::json!({
                        "id": body["id"],
                        "result": {},
                        "error": null
                    }))
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let clock = Arc::new(crate::ControllableIndexerClock::new(Utc::now()));
        let mut cfg = test_cfg(format!("http://{addr}/"));
        cfg.kind = IndexerKind::BtnJsonRpc;
        cfg.burst = 1;
        cfg.requests_per_minute = 1;
        let hub = crate::IndexerHub::from_configs_with_clock(
            &[cfg],
            monarr_db::Database::open_in_memory().unwrap(),
            monarr_core::EventBus::default(),
            clock,
        )
        .unwrap();
        let client = hub.btn_rpc_client().expect("btn client registered");
        let snap = client.fetch_intel_snapshot().await;
        // Call 1 consumes the single token; call 2 hits local rate limit and short-circuits 3..5.
        assert_eq!(call_count.load(Ordering::SeqCst), 1);
        assert!(snap
            .errors
            .get("tv_news")
            .is_some_and(|m| m.contains("rate limited")));
        for feed in ["blog", "user_stats", "inbox"] {
            assert!(
                snap.errors
                    .get(feed)
                    .is_some_and(|m| m.starts_with("short-circuited:")),
                "expected short-circuit on {feed}: {:?}",
                snap.errors
            );
        }
    }

    #[tokio::test]
    async fn btn_hourly_budget_caps_at_150_calls() {
        let cfg = IndexerConfig {
            max_queries_per_hour: Some(500),
            ..test_cfg("http://127.0.0.1:9/".into())
        };
        let client = BtnJsonRpcClient::from_config(&cfg).unwrap();
        assert_eq!(client.budget.max_per_hour(), 150);
        for _ in 0..150 {
            assert!(client
                .budget
                .try_acquire(IndexerSearchIntent::Interactive)
                .await
                .is_ok());
        }
        assert!(client
            .budget
            .try_acquire(IndexerSearchIntent::Interactive)
            .await
            .is_err());
    }

    #[tokio::test]
    async fn fetch_intel_snapshot_stale_while_revalidate_is_non_blocking_and_single_flight() {
        use std::sync::atomic::AtomicUsize;
        let get_news_calls = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&get_news_calls);

        let app = Router::new().route(
            "/",
            post(move |Json(body): Json<serde_json::Value>| {
                let counter = Arc::clone(&counter);
                async move {
                    let method = body["method"].as_str().unwrap_or("");
                    if method == "getNews" {
                        counter.fetch_add(1, Ordering::SeqCst);
                        tokio::time::sleep(Duration::from_millis(120)).await;
                        return Json(serde_json::json!({
                            "id": body["id"],
                            "result": {
                                "1": { "ID": "1", "Title": "Fresh News", "Body": "fresh", "Time": "1737000000" }
                            },
                            "error": null
                        }));
                    }
                    Json(serde_json::json!({
                        "id": body["id"],
                        "result": {},
                        "error": null
                    }))
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let client = BtnJsonRpcClient::from_config(&test_cfg(format!("http://{addr}/"))).unwrap();
        let stale_snap = BtnIntelSnapshot {
            news: vec![BtnPostRecord {
                id: "0".into(),
                title: "Stale News".into(),
                excerpt: "stale".into(),
                time_unix: None,
                author: None,
            }],
            tv_news: Vec::new(),
            blog: Vec::new(),
            user_stats: Vec::new(),
            inbox: BtnInboxResult::default(),
            errors: BTreeMap::new(),
            fetched_at: Utc::now(),
        };
        *client.intel_cache.write().await = Some((
            Instant::now() - Duration::from_secs(BTN_INTEL_CACHE_TTL_SECS + 10),
            stale_snap,
        ));

        let start = Instant::now();
        let snaps = tokio::join!(
            client.fetch_intel_snapshot(),
            client.fetch_intel_snapshot(),
            client.fetch_intel_snapshot(),
            client.fetch_intel_snapshot(),
            client.fetch_intel_snapshot(),
        );
        assert!(
            start.elapsed() < Duration::from_millis(80),
            "stale-while-revalidate must return immediately without awaiting slow RPC refresh"
        );
        for s in [&snaps.0, &snaps.1, &snaps.2, &snaps.3, &snaps.4] {
            assert_eq!(s.news[0].title, "Stale News");
        }

        // Wait for background single-flight refresh to finish.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            let cur = client.fetch_intel_snapshot().await;
            if cur.news.first().is_some_and(|n| n.title == "Fresh News") {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "background refresh did not complete"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(
            get_news_calls.load(Ordering::SeqCst),
            1,
            "concurrent stale reads must trigger only a single-flight background refresh"
        );
    }

    #[tokio::test]
    async fn btn_search_with_intent_forwards_intent_and_resolver_rejects_html_url() {
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_c = Arc::clone(&calls);

        let app = Router::new().route(
            "/",
            post(move |Json(body): Json<serde_json::Value>| {
                let c = Arc::clone(&calls_c);
                async move {
                    c.fetch_add(1, Ordering::Relaxed);
                    let tid = body
                        .pointer("/params/1/id")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(1);
                    let dl = if tid == 666 {
                        "https://broadcasthe.net/torrents.php?id=666"
                    } else {
                        "https://broadcasthe.net/torrents.php?action=download&id=123"
                    };
                    Json(serde_json::json!({
                        "id": body["id"],
                        "result": {
                            "results": "1",
                            "torrents": {
                                "1": {
                                    "TorrentID": tid,
                                    "Series": "Severance",
                                    "ReleaseName": "Severance.S02E01.1080p",
                                    "DownloadURL": dl
                                }
                            }
                        },
                        "error": null
                    }))
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let shared_budget = Arc::new(PersistentHourlyQuotaBudget::in_memory("btn", 3, 2));
        let client = BtnJsonRpcClient::from_parts_with_budget(
            &test_cfg(format!("http://{addr}/")),
            build_no_proxy_http_client("test-btn").unwrap(),
            Arc::clone(&shared_budget),
        );

        // BacklogHunt consumes 1/3 (remaining=2 <= reserve=2).
        let first = client
            .search_with_intent(
                &SearchQuery {
                    tvdb_id: Some(371980),
                    ..Default::default()
                },
                IndexerSearchIntent::BacklogHunt,
            )
            .await;
        assert!(first.is_ok());

        // Second BacklogHunt yields because intent is forwarded (not hardcoded Interactive).
        let second = client
            .search_with_intent(
                &SearchQuery {
                    tvdb_id: Some(371981),
                    ..Default::default()
                },
                IndexerSearchIntent::BacklogHunt,
            )
            .await;
        assert!(second.is_err());

        // BtnTorrentIdResolver resolves safe download URLs via RacerAnnounce (ignoring reserve).
        let spec = client.resolve_btn_torrent_id("123").await.unwrap();
        assert_eq!(
            spec.download_url.expose_secret(),
            "https://broadcasthe.net/torrents.php?action=download&id=123"
        );
        assert_eq!(shared_budget.remaining(), 1);

        // Unsafe non-download BTN HTML URL is rejected by assert_safe_btn_download_url.
        let html_err = client.resolve_btn_torrent_id("666").await.unwrap_err();
        assert!(matches!(html_err, MonarrError::Policy(_)));
    }

    #[test]
    fn assert_safe_btn_download_url_blocks_html_pages_and_query_spoofing() {
        for ok in [
            "https://broadcasthe.net/torrents.php?action=download&id=12345",
            "https://broadcasthe.net/torrents.php?id=12345&action=download&authkey=a&torrent_pass=b",
            "https://www.broadcasthe.net/torrents.php?action=download&id=9",
            "https://landof.tv/torrents.php?action=download&id=42",
            "https://sub.landof.tv/torrents.php?action=download&id=42",
        ] {
            assert!(
                assert_safe_btn_download_url(ok).is_ok(),
                "expected valid BTN download URL to pass: {ok}"
            );
        }

        for bad in [
            "not-a-url",
            "javascript:alert(1)",
            "file:///etc/passwd",
            "https://broadcasthe.net/",
            "https://broadcasthe.net/series.php?id=1",
            "https://broadcasthe.net/rules.php?p=clients",
            "https://broadcasthe.net/kb.php?id=246",
            "https://broadcasthe.net/user.php?id=1",
            "https://broadcasthe.net/torrents.php?id=666",
            "https://broadcasthe.net/torrents.php?x=action=download&id=666",
            "https://broadcasthe.net/torrents.php?action=details&id=666",
            "https://broadcasthe.net/torrents.php?action=download&action=details&id=666",
            "https://broadcasthe.net/torrents.php/extra?action=download&id=666",
            "https://broadcasthe.net./series.php?id=1",
            "https://landof.tv/series.php?id=1",
            "https://tracker.landof.tv/rules.php",
        ] {
            let err = assert_safe_btn_download_url(bad).unwrap_err();
            assert!(
                matches!(err, MonarrError::Policy(_)),
                "expected Policy rejection for {bad}, got {err:?}"
            );
        }
    }
}
