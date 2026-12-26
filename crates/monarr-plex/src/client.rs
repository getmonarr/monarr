use chrono::{DateTime, TimeZone, Utc};
use monarr_core::{MonarrError, Result, SecretString};
use monarr_kernel::{
    read_bounded_bytes, read_bounded_json, redact_error, validate_http_url_with_policy,
    HttpClientPool, IpScopePolicy,
};
use monarr_storage::artwork::{validate_image_magic, MAX_ARTWORK_BYTES};
use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use quick_xml::events::Event as XmlEvent;
use quick_xml::Reader as XmlReader;
use reqwest::{Client, Method, Response, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};
use tracing::warn;

pub const PLEX_COLLECTION_PAGE_SIZE: usize = 200;
pub const PLEX_COLLECTION_BATCH_SIZE: usize = 50;
pub const PLEX_MAX_PAGES: usize = 500;
pub const OVERLAY_SOURCE_MAX_BYTES: usize = 4 * 1024 * 1024;
const PLEX_ERROR_SNIPPET_MAX_BYTES: usize = 64 * 1024;
const PLEX_SMALL_RESPONSE_MAX_BYTES: usize = 4 * 1024 * 1024;
const PLEX_PAGE_JSON_MAX_BYTES: usize = 16 * 1024 * 1024;
const PLEX_DEFAULT_TIMEOUT: Duration = Duration::from_secs(8);
const PLEX_HEAVY_TIMEOUT: Duration = Duration::from_secs(30);

async fn read_bounded_text(resp: Response, max_bytes: usize) -> Result<String> {
    let bytes = read_bounded_bytes(resp, max_bytes).await?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}
const PLEX_QUERY_UNRESERVED: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlexIdentity {
    pub machine_identifier: String,
    pub version: Option<String>,
    pub friendly_name: Option<String>,
    pub latency_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlexSection {
    pub key: String,
    pub title: String,
    pub section_type: String,
    pub uuid: Option<String>,
    pub locations: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlexMediaItem {
    pub rating_key: String,
    pub section_key: String,
    pub item_type: String,
    pub parent_rating_key: Option<String>,
    pub title: String,
    pub year: Option<u16>,
    pub guids: Vec<String>,
    pub file_paths: Vec<String>,
    pub thumb_path: Option<String>,
    pub art_path: Option<String>,
    pub view_count: i64,
    pub last_viewed_at: Option<DateTime<Utc>>,
    pub added_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone)]
pub struct PlexPage<T> {
    pub total_size: usize,
    pub raw_count: usize,
    pub items: Vec<T>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlexSessionSummary {
    pub session_key: String,
    pub rating_key: String,
    pub parent_rating_key: Option<String>,
    pub title: String,
    pub parent_title: Option<String>,
    pub grandparent_title: Option<String>,
    pub item_type: String,
    pub user: String,
    pub player: String,
    pub platform: Option<String>,
    pub state: String,
    pub decision: String,
    pub is_transcode: bool,
    pub transcode_detail: Option<String>,
    pub bitrate_kbps: Option<u64>,
    pub view_offset_ms: u64,
    pub duration_ms: u64,
    pub progress_pct: f64,
    pub thumb_path: Option<String>,
    pub catalog_item_id: Option<String>,
    pub player_ip: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlexHistoryItem {
    pub rating_key: String,
    pub parent_rating_key: Option<String>,
    pub title: String,
    pub item_type: String,
    pub account_id: String,
    pub account_name: String,
    pub viewed_at: DateTime<Utc>,
    pub thumb_path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PlexCollectionInfo {
    pub rating_key: String,
    pub title: String,
    pub section_key: String,
    pub smart: bool,
    pub child_count: u64,
    pub summary: Option<String>,
    pub title_sort: Option<String>,
    pub collection_mode: Option<i32>,
    pub collection_sort: Option<i32>,
    pub thumb_path: Option<String>,
    pub labels: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PlexPlaylistInfo {
    pub rating_key: String,
    pub title: String,
    pub playlist_type: String,
    pub smart: bool,
    pub leaf_count: u64,
    pub summary: Option<String>,
    pub thumb_path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PlexMatchCandidate {
    pub guid: String,
    pub name: String,
    pub year: Option<u16>,
    pub score: Option<i64>,
    pub summary: Option<String>,
    pub thumb: Option<String>,
    pub source: Option<String>,
}

pub(crate) fn validate_rating_key(raw: &str) -> Result<&str> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 64
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(MonarrError::Parse("invalid plex rating_key".into()));
    }
    Ok(trimmed)
}

pub(crate) fn validate_match_guid(raw: &str) -> Result<&str> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 256
        || trimmed
            .bytes()
            .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
    {
        return Err(MonarrError::Parse("invalid plex match guid".into()));
    }
    Ok(trimmed)
}

pub(crate) fn validate_match_name(raw: &str) -> Result<&str> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.chars().count() > 256
        || trimmed.bytes().any(|b| b.is_ascii_control())
    {
        return Err(MonarrError::Parse("invalid plex match name".into()));
    }
    Ok(trimmed)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PlexPosterInfo {
    pub key: String,
    pub rating_key: String,
    pub selected: bool,
    pub thumb: Option<String>,
    pub provider: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PlexMetadataUpdate {
    pub title: Option<String>,
    pub sort_title: Option<String>,
    pub original_title: Option<String>,
    pub summary: Option<String>,
    pub tagline: Option<String>,
    pub content_rating: Option<String>,
    pub rating: Option<f64>,
    pub audience_rating: Option<f64>,
    pub studio: Option<String>,
    pub genres: Option<Vec<String>>,
    pub labels: Option<Vec<String>>,
    pub lock_fields: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlexMetadataDetail {
    pub rating_key: String,
    pub title: String,
    pub sort_title: Option<String>,
    pub original_title: Option<String>,
    pub summary: Option<String>,
    pub tagline: Option<String>,
    pub content_rating: Option<String>,
    pub rating: Option<f64>,
    pub audience_rating: Option<f64>,
    pub studio: Option<String>,
    pub thumb_path: Option<String>,
    pub art_path: Option<String>,
    pub labels: Vec<String>,
    pub genres: Vec<String>,
    pub collections: Vec<String>,
}

#[derive(Clone)]
pub struct PlexClient {
    base_url: String,
    token: SecretString,
    client_id: String,
    http: Client,
    stream_http: Client,
}

impl PlexClient {
    pub fn new(base_url: &str, token: SecretString, client_id: String) -> Result<Self> {
        let trimmed = base_url.trim().trim_end_matches('/').to_string();
        if trimmed.is_empty() {
            return Err(MonarrError::Config("plex.url is empty".into()));
        }
        let parsed =
            validate_http_url_with_policy(&trimmed, IpScopePolicy::AllowPrivateButBlockMetadata)
                .map_err(|e| MonarrError::Config(format!("invalid plex.url: {e}")))?;
        if parsed.host_str().is_none() {
            return Err(MonarrError::Config(
                "plex.url must use http:// or https:// with a valid host".into(),
            ));
        }
        if !parsed.username().is_empty()
            || parsed.password().is_some()
            || parsed.query().is_some()
            || parsed.fragment().is_some()
        {
            return Err(MonarrError::Config(
                "plex.url must not contain embedded credentials, query parameters, or fragments"
                    .into(),
            ));
        }

        let pool = HttpClientPool::shared();
        let http = pool.no_redirect_lan_safe().clone();
        let stream_http = pool.streaming_lan_safe().clone();

        Ok(Self {
            base_url: trimmed,
            token,
            client_id,
            http,
            stream_http,
        })
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Build a sanitized URL string for logging (strips query parameters).
    pub fn safe_endpoint_for_log(&self, path: &str) -> String {
        format!(
            "{}{}",
            self.base_url,
            path.split('?').next().unwrap_or(path)
        )
    }

    fn apply_plex_headers(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        req.header("Accept", "application/json")
            .header("X-Plex-Product", "Monarr")
            .header("X-Plex-Version", env!("CARGO_PKG_VERSION"))
            .header("X-Plex-Client-Identifier", &self.client_id)
            .header("X-Plex-Platform", "Rust")
            .header("X-Plex-Token", self.token.expose_secret())
    }

    pub(super) async fn send_method(
        &self,
        method: Method,
        path: &str,
        extra_headers: &[(&str, String)],
        body: Option<(Vec<u8>, &str)>,
    ) -> Result<Response> {
        self.send_method_with_timeout(method, path, extra_headers, body, PLEX_DEFAULT_TIMEOUT)
            .await
    }

    pub(super) async fn send_method_with_timeout(
        &self,
        method: Method,
        path: &str,
        extra_headers: &[(&str, String)],
        body: Option<(Vec<u8>, &str)>,
        timeout: Duration,
    ) -> Result<Response> {
        let url = format!("{}{}", self.base_url, path);
        let mut req =
            self.apply_plex_headers(self.http.request(method.clone(), &url).timeout(timeout));
        for (k, v) in extra_headers {
            req = req.header(*k, v);
        }
        if let Some((bytes, content_type)) = body {
            req = req.header("Content-Type", content_type).body(bytes);
        }
        let resp = req.send().await.map_err(|e| {
            MonarrError::Network(format!(
                "plex {} '{}' failed: {}",
                method,
                self.safe_endpoint_for_log(path),
                redact_error(&e.without_url())
            ))
        })?;
        let status = resp.status();
        if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
            return Err(MonarrError::Policy(format!(
                "plex authentication rejected (HTTP {})",
                status.as_u16()
            )));
        }
        if !status.is_success() {
            let endpoint = self.safe_endpoint_for_log(path);
            let snippet = read_bounded_text(resp, PLEX_ERROR_SNIPPET_MAX_BYTES)
                .await
                .ok()
                .map(|body| {
                    let compact: String = body.split_whitespace().collect::<Vec<_>>().join(" ");
                    let tok = self.token.expose_secret();
                    let tok_scrubbed = if !tok.is_empty() {
                        compact.replace(tok, "REDACTED")
                    } else {
                        compact
                    };
                    let redacted = monarr_core::redact_embedded_urls(&tok_scrubbed);
                    redacted.chars().take(240).collect::<String>()
                })
                .filter(|s| !s.is_empty());
            let detail = match snippet {
                Some(s) => format!("plex {method} '{endpoint}' HTTP {}: {s}", status.as_u16()),
                None => format!("plex {method} '{endpoint}' HTTP {}", status.as_u16()),
            };
            if status == StatusCode::NOT_FOUND {
                return Err(MonarrError::NotFound(detail));
            }
            if status.is_client_error()
                && !matches!(
                    status,
                    StatusCode::REQUEST_TIMEOUT | StatusCode::TOO_MANY_REQUESTS
                )
            {
                return Err(MonarrError::Parse(detail));
            }
            return Err(MonarrError::Network(detail));
        }
        Ok(resp)
    }

    async fn send_checked(&self, path: &str, extra_headers: &[(&str, String)]) -> Result<Response> {
        self.send_method(Method::GET, path, extra_headers, None)
            .await
    }

    async fn send_checked_heavy(
        &self,
        path: &str,
        extra_headers: &[(&str, String)],
    ) -> Result<Response> {
        self.send_method_with_timeout(Method::GET, path, extra_headers, None, PLEX_HEAVY_TIMEOUT)
            .await
    }

    pub async fn identity(&self) -> Result<PlexIdentity> {
        let started = Instant::now();
        let resp = self.send_checked("/identity", &[]).await?;
        let latency_ms = started.elapsed().as_millis() as u64;
        let text = read_bounded_text(resp, PLEX_SMALL_RESPONSE_MAX_BYTES).await?;

        if let Ok(val) = serde_json::from_str::<Value>(&text) {
            let mc = val.get("MediaContainer").unwrap_or(&val);
            if let Some(mid) = mc.get("machineIdentifier").and_then(Value::as_str) {
                return Ok(PlexIdentity {
                    machine_identifier: mid.to_string(),
                    version: mc
                        .get("version")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned),
                    friendly_name: mc
                        .get("friendlyName")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned),
                    latency_ms,
                });
            }
        }

        parse_identity_xml(&text, latency_ms)
    }

    // Never propagate a server response, error snippet, or URL from this endpoint.
    // A preferences document may contain credentials and private network details.
    pub(crate) async fn read_preferences(&self) -> Result<Value> {
        let unavailable = |_| MonarrError::Network("Plex preferences unavailable".into());
        let resp = self
            .send_checked("/:/prefs", &[])
            .await
            .map_err(unavailable)?;
        read_bounded_json(resp, PLEX_SMALL_RESPONSE_MAX_BYTES)
            .await
            .map_err(unavailable)
    }

    pub(crate) async fn put_preferences(&self, query: &str) -> Result<()> {
        self.send_method(Method::PUT, &format!("/:/prefs?{query}"), &[], None)
            .await
            .map_err(|_| {
                MonarrError::Network(
                    "Plex settings write unconfirmed. Read current values before retrying".into(),
                )
            })?;
        Ok(())
    }

    pub async fn sections(&self) -> Result<Vec<PlexSection>> {
        let resp = self.send_checked("/library/sections", &[]).await?;
        let val: Value = read_bounded_json(resp, PLEX_SMALL_RESPONSE_MAX_BYTES).await?;
        let dirs = val
            .pointer("/MediaContainer/Directory")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();

        let mut out = Vec::with_capacity(dirs.len());
        for d in dirs {
            let Some(key) = d.get("key").and_then(Value::as_str) else {
                continue;
            };
            let title = d
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("Library")
                .to_string();
            let section_type = d
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_string();
            let uuid = d.get("uuid").and_then(Value::as_str).map(ToOwned::to_owned);
            let locations = d
                .get("Location")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|l| {
                            l.get("path").and_then(Value::as_str).map(ToOwned::to_owned)
                        })
                        .collect()
                })
                .unwrap_or_default();
            out.push(PlexSection {
                key: key.to_string(),
                title,
                section_type,
                uuid,
                locations,
            });
        }
        Ok(out)
    }

    pub async fn section_items_page(
        &self,
        section_key: &str,
        start: usize,
        size: usize,
    ) -> Result<PlexPage<PlexMediaItem>> {
        let encoded_sec = utf8_percent_encode(section_key, NON_ALPHANUMERIC).to_string();
        let path = format!("/library/sections/{encoded_sec}/all?includeGuids=1&includeLocations=1");
        let resp = self
            .send_checked_heavy(
                &path,
                &[
                    ("X-Plex-Container-Start", start.to_string()),
                    ("X-Plex-Container-Size", size.to_string()),
                ],
            )
            .await?;
        let val: Value = read_bounded_json(resp, PLEX_PAGE_JSON_MAX_BYTES).await?;
        let mc = val.get("MediaContainer").unwrap_or(&val);
        let total_size = mc
            .get("totalSize")
            .or_else(|| mc.get("size"))
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize;
        let meta = mc
            .get("Metadata")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let raw_count = meta.len();

        let items = meta
            .iter()
            .filter_map(|m| parse_metadata_item(m, section_key))
            .collect();
        Ok(PlexPage {
            total_size,
            raw_count,
            items,
        })
    }

    pub async fn refresh_section_path(
        &self,
        section_key: &str,
        plex_path: Option<&str>,
    ) -> Result<u16> {
        let encoded_sec = utf8_percent_encode(section_key, NON_ALPHANUMERIC).to_string();
        let path = match plex_path.filter(|p| !p.trim().is_empty()) {
            Some(p) => {
                let enc_p = utf8_percent_encode(p, NON_ALPHANUMERIC).to_string();
                format!("/library/sections/{encoded_sec}/refresh?path={enc_p}")
            }
            None => format!("/library/sections/{encoded_sec}/refresh"),
        };
        let resp = self.send_checked(&path, &[]).await?;
        Ok(resp.status().as_u16())
    }

    /// Fetch Plex account ID -> display name mappings (`GET /accounts`).
    pub async fn list_accounts(&self) -> Result<HashMap<String, String>> {
        let resp = self.send_checked("/accounts", &[]).await?;
        let val: Value = read_bounded_json(resp, PLEX_SMALL_RESPONSE_MAX_BYTES).await?;
        let accounts = val
            .pointer("/MediaContainer/Account")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut map = HashMap::with_capacity(accounts.len());
        for acct in accounts {
            let Some(id) = acct.get("id").and_then(|v| {
                v.as_u64().map(|n| n.to_string()).or_else(|| {
                    v.as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToOwned::to_owned)
                })
            }) else {
                continue;
            };
            let name = acct
                .get("name")
                .or_else(|| acct.get("title"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            if let Some(n) = name {
                map.insert(id, n);
            }
        }
        Ok(map)
    }

    pub async fn sessions(
        &self,
        mask_usernames: bool,
        include_ips: bool,
    ) -> Result<Vec<PlexSessionSummary>> {
        Ok(self.session_poll(mask_usernames, include_ips).await?.0)
    }

    pub(crate) async fn session_poll(
        &self,
        mask_usernames: bool,
        include_ips: bool,
    ) -> Result<(Vec<PlexSessionSummary>, bool)> {
        let resp = self.send_checked("/status/sessions", &[]).await?;
        let val: Value = read_bounded_json(resp, PLEX_SMALL_RESPONSE_MAX_BYTES).await?;
        let meta = val
            .pointer("/MediaContainer/Metadata")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default();
        let explicit = matches!(meta, [only] if explicit_direct_play(only))
            && ["size", "totalSize"].into_iter().all(|field| {
                val["MediaContainer"]
                    .get(field)
                    .is_none_or(|n| n.as_u64() == Some(1))
            });
        let rows = meta
            .iter()
            .map(|m| parse_session_item(m, mask_usernames, include_ips))
            .collect();
        Ok((rows, explicit))
    }

    /// Fetch one oldest-first page of server-wide watch history.
    ///
    /// Returns the parsed rows plus the raw row count of the page. Pagination and
    /// end-of-history detection must use the raw count because unparseable rows are dropped.
    /// Oldest-first order lets a page-capped scan resume from its last row without gaps.
    pub async fn history(
        &self,
        since_epoch: Option<i64>,
        start: usize,
        size: usize,
    ) -> Result<(Vec<PlexHistoryItem>, usize)> {
        let path = match since_epoch {
            Some(ts) => {
                format!("/status/sessions/history/all?sort=viewedAt:asc&viewedAt%3E={ts}")
            }
            None => "/status/sessions/history/all?sort=viewedAt:asc".to_string(),
        };
        let resp = self
            .send_checked_heavy(
                &path,
                &[
                    ("X-Plex-Container-Start", start.to_string()),
                    ("X-Plex-Container-Size", size.to_string()),
                ],
            )
            .await?;
        let val: Value = read_bounded_json(resp, PLEX_PAGE_JSON_MAX_BYTES).await?;
        let meta = val
            .pointer("/MediaContainer/Metadata")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let raw_len = meta.len();
        Ok((
            meta.iter().filter_map(parse_history_item).collect(),
            raw_len,
        ))
    }

    pub async fn fetch_transcoded_artwork(
        &self,
        thumb_path: &str,
        width: u32,
        height: u32,
    ) -> Result<(Vec<u8>, String)> {
        let is_artwork_endpoint = match thumb_path.split('/').skip(1).collect::<Vec<_>>().as_slice()
        {
            ["library", "metadata", _, kind, ..] => matches!(
                *kind,
                "thumb"
                    | "art"
                    | "banner"
                    | "composite"
                    | "poster"
                    | "squareArt"
                    | "clearLogo"
                    | "theme"
            ),
            ["library", "sections", _, kind, ..] => {
                matches!(*kind, "thumb" | "art" | "banner" | "composite")
            }
            [":", "resources", _, ..] => true,
            _ => false,
        };
        if !thumb_path.starts_with('/')
            || thumb_path.starts_with("//")
            || thumb_path.contains(['%', '?', '#', '\r', '\n', '\0', '\\'])
            || thumb_path
                .split('/')
                .skip(1)
                .any(|seg| seg.is_empty() || seg == "." || seg == "..")
            || !is_artwork_endpoint
        {
            return Err(MonarrError::Parse(
                "invalid plex thumb path (must be clean server-relative artwork path)".into(),
            ));
        }
        let enc_thumb = utf8_percent_encode(thumb_path, NON_ALPHANUMERIC).to_string();
        let path = format!(
            "/photo/:/transcode?width={width}&height={height}&minSize=1&upscale=0&url={enc_thumb}"
        );
        let mut resp = self.send_checked_heavy(&path, &[]).await?;
        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if !matches!(
            content_type.as_str(),
            "image/jpeg" | "image/jpg" | "image/png" | "image/webp"
        ) {
            return Err(MonarrError::Parse(format!(
                "unexpected plex artwork content-type '{content_type}'"
            )));
        }
        if let Some(len) = resp.content_length() {
            if len > MAX_ARTWORK_BYTES as u64 {
                return Err(MonarrError::Parse(
                    "plex artwork exceeds 10 MiB limit".into(),
                ));
            }
        }
        let initial_cap = resp
            .content_length()
            .map(|l| (l as usize).min(MAX_ARTWORK_BYTES))
            .unwrap_or(0);
        let mut bytes = Vec::with_capacity(initial_cap);
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| MonarrError::Network(redact_error(&e.without_url())))?
        {
            if bytes.len().saturating_add(chunk.len()) > MAX_ARTWORK_BYTES {
                return Err(MonarrError::Parse(
                    "plex artwork exceeds 10 MiB limit".into(),
                ));
            }
            bytes.extend_from_slice(&chunk);
        }
        let verified_ct = validate_image_magic(&bytes).ok_or_else(|| {
            MonarrError::Parse(
                "plex artwork rejected: payload failed JPEG/PNG/WebP magic-byte verification (SVG/HTML blocked)"
                    .into(),
            )
        })?;
        Ok((bytes, verified_ct.to_string()))
    }

    /// Fetch a transcoded poster strictly bounded to `OVERLAY_SOURCE_MAX_BYTES` (4 MiB)
    /// and validated by image magic bytes for safe in-memory overlay compositing.
    pub async fn fetch_overlay_source_poster(
        &self,
        thumb_path: &str,
        max_w: u32,
        max_h: u32,
    ) -> Result<(Vec<u8>, String)> {
        let (bytes, _reported_ct) = self
            .fetch_transcoded_artwork(thumb_path, max_w, max_h)
            .await?;
        if bytes.len() > OVERLAY_SOURCE_MAX_BYTES {
            return Err(MonarrError::Parse(format!(
                "plex overlay source poster ({} bytes) exceeds 4 MiB cap",
                bytes.len()
            )));
        }
        let ct = validate_image_magic(&bytes).ok_or_else(|| {
            MonarrError::Parse("plex overlay source poster failed magic byte check".into())
        })?;
        Ok((bytes, ct.to_string()))
    }

    /// Paginated list of Plex collections in `section_key` (`X-Plex-Container-Size: 200`).
    pub async fn list_collections(&self, section_key: &str) -> Result<Vec<PlexCollectionInfo>> {
        let enc_sec = utf8_percent_encode(section_key, NON_ALPHANUMERIC).to_string();
        let mut out = Vec::new();
        let mut start = 0usize;
        for page_idx in 0..PLEX_MAX_PAGES {
            let path = format!("/library/sections/{enc_sec}/collections");
            let resp = self
                .send_checked_heavy(
                    &path,
                    &[
                        ("X-Plex-Container-Start", start.to_string()),
                        (
                            "X-Plex-Container-Size",
                            PLEX_COLLECTION_PAGE_SIZE.to_string(),
                        ),
                    ],
                )
                .await?;
            let val: Value = read_bounded_json(resp, PLEX_PAGE_JSON_MAX_BYTES).await?;
            let mc = val.get("MediaContainer").unwrap_or(&val);
            let total_size = mc
                .get("totalSize")
                .or_else(|| mc.get("size"))
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize;
            let meta = mc
                .get("Metadata")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if meta.is_empty() {
                return Ok(out);
            }
            let page_len = meta.len();
            for m in &meta {
                if let Some(info) = parse_collection_info(m, section_key) {
                    out.push(info);
                }
            }
            start = start.saturating_add(page_len);
            if page_len < PLEX_COLLECTION_PAGE_SIZE || (total_size > 0 && start >= total_size) {
                return Ok(out);
            }
            if page_idx + 1 == PLEX_MAX_PAGES {
                return Err(MonarrError::Policy(
                    "plex list_collections exceeded maximum page limit".into(),
                ));
            }
        }
        Ok(out)
    }

    /// Paginated list of member item `ratingKey`s inside a Plex collection.
    pub async fn collection_items(&self, collection_rating_key: &str) -> Result<Vec<String>> {
        let enc_col = utf8_percent_encode(collection_rating_key, NON_ALPHANUMERIC).to_string();
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        let mut start = 0usize;
        for page_idx in 0..PLEX_MAX_PAGES {
            let path = format!("/library/collections/{enc_col}/children");
            let resp = self
                .send_checked_heavy(
                    &path,
                    &[
                        ("X-Plex-Container-Start", start.to_string()),
                        (
                            "X-Plex-Container-Size",
                            PLEX_COLLECTION_PAGE_SIZE.to_string(),
                        ),
                    ],
                )
                .await?;
            let val: Value = read_bounded_json(resp, PLEX_PAGE_JSON_MAX_BYTES).await?;
            let mc = val.get("MediaContainer").unwrap_or(&val);
            let total_size = mc
                .get("totalSize")
                .or_else(|| mc.get("size"))
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize;
            let meta = mc
                .get("Metadata")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if meta.is_empty() {
                return Ok(out);
            }
            let page_len = meta.len();
            for m in &meta {
                if let Some(rk) = json_rating_key(m) {
                    if seen.insert(rk.clone()) {
                        out.push(rk);
                    }
                }
            }
            start = start.saturating_add(page_len);
            if page_len < PLEX_COLLECTION_PAGE_SIZE || (total_size > 0 && start >= total_size) {
                return Ok(out);
            }
            if page_idx + 1 == PLEX_MAX_PAGES {
                return Err(MonarrError::Policy(
                    "plex collection_items exceeded maximum page limit".into(),
                ));
            }
        }
        Ok(out)
    }

    /// Non-destructively create a Plex collection with `initial_rating_keys` (chunked <= 50/call).
    pub async fn create_collection(
        &self,
        machine_id: &str,
        section_key: &str,
        plex_type: u8,
        title: &str,
        initial_rating_keys: &[String],
    ) -> Result<PlexCollectionInfo> {
        let mut seen = HashSet::with_capacity(initial_rating_keys.len());
        let mut clean_keys = Vec::with_capacity(initial_rating_keys.len());
        for rk in initial_rating_keys {
            let trimmed = rk.trim();
            if !trimmed.is_empty() && seen.insert(trimmed) {
                clean_keys.push(trimmed.to_string());
            }
        }
        let enc_title = utf8_percent_encode(title, NON_ALPHANUMERIC).to_string();
        let enc_sec = utf8_percent_encode(section_key, NON_ALPHANUMERIC).to_string();
        let mut chunks = clean_keys.chunks(PLEX_COLLECTION_BATCH_SIZE);
        let first_batch = chunks.next().unwrap_or(&[]);
        let mut path = format!(
            "/library/collections?type={plex_type}&title={enc_title}&smart=0&sectionId={enc_sec}"
        );
        if !first_batch.is_empty() {
            let uri = build_plex_metadata_uri(machine_id, first_batch);
            let enc_uri = utf8_percent_encode(&uri, PLEX_QUERY_UNRESERVED).to_string();
            path.push_str(&format!("&uri={enc_uri}"));
        }
        let resp = self.send_method(Method::POST, &path, &[], None).await?;
        let val: Value = read_bounded_json(resp, PLEX_SMALL_RESPONSE_MAX_BYTES).await?;
        let mut info = val
            .pointer("/MediaContainer/Metadata/0")
            .and_then(|m| parse_collection_info(m, section_key))
            .ok_or_else(|| {
                MonarrError::Parse("create_collection response missing Metadata[0]".into())
            })?;
        let mut actual_count = first_batch.len() as u64;
        for batch in chunks {
            actual_count = actual_count.saturating_add(
                self.add_items_to_collection(machine_id, &info.rating_key, batch)
                    .await? as u64,
            );
        }
        info.child_count = if info.child_count > 0 && actual_count == clean_keys.len() as u64 {
            info.child_count
        } else {
            actual_count
        };
        Ok(info)
    }

    /// Non-destructively add items to an existing Plex collection in chunks of <= 50 keys.
    /// When a multi-key batch receives a deterministic 400/404 (`Parse`/`NotFound`), bisects to
    /// isolate and skip stale rating keys while failing fast if the collection rejects all items.
    pub async fn add_items_to_collection(
        &self,
        machine_id: &str,
        collection_rating_key: &str,
        rating_keys: &[String],
    ) -> Result<usize> {
        let mid = machine_id.trim();
        if mid.is_empty() {
            return Err(MonarrError::Config("plex machine_id is empty".into()));
        }
        let mut seen = HashSet::with_capacity(rating_keys.len());
        let mut clean_keys = Vec::with_capacity(rating_keys.len());
        for rk in rating_keys {
            let trimmed = rk.trim();
            if !trimmed.is_empty() && seen.insert(trimmed) {
                clean_keys.push(trimmed.to_string());
            }
        }
        if clean_keys.is_empty() {
            return Ok(0);
        }
        let enc_col = utf8_percent_encode(collection_rating_key, NON_ALPHANUMERIC).to_string();
        let mut added = 0usize;
        for batch in clean_keys.chunks(PLEX_COLLECTION_BATCH_SIZE) {
            match self.put_collection_items_batch(mid, &enc_col, batch).await {
                Ok(()) => added += batch.len(),
                Err(err @ (MonarrError::Parse(_) | MonarrError::NotFound(_)))
                    if batch.len() > 1 =>
                {
                    added += self
                        .bisect_collection_items_batch(
                            mid,
                            collection_rating_key,
                            &enc_col,
                            batch,
                            err,
                        )
                        .await?;
                }
                Err(e) => return Err(e),
            }
        }
        Ok(added)
    }

    async fn put_collection_items_batch(
        &self,
        machine_id: &str,
        enc_col: &str,
        batch: &[String],
    ) -> Result<()> {
        let uri = build_plex_metadata_uri(machine_id, batch);
        let enc_uri = utf8_percent_encode(&uri, PLEX_QUERY_UNRESERVED).to_string();
        let path = format!("/library/collections/{enc_col}/items?uri={enc_uri}");
        self.send_method(Method::PUT, &path, &[], None).await?;
        Ok(())
    }

    async fn bisect_collection_items_batch(
        &self,
        machine_id: &str,
        collection_rating_key: &str,
        enc_col: &str,
        batch: &[String],
        batch_err: MonarrError,
    ) -> Result<usize> {
        // Probe first and last key when chunk > 2: if both single-key PUTs fail with 400/404,
        // the collection itself is rejecting updates (smart/deleted), so bail out in 2 probes.
        if batch.len() > 2 {
            let first_res = self
                .put_collection_items_batch(machine_id, enc_col, &batch[..1])
                .await;
            let last_res = self
                .put_collection_items_batch(machine_id, enc_col, &batch[batch.len() - 1..])
                .await;
            match (first_res, last_res) {
                (
                    Err(e @ (MonarrError::Parse(_) | MonarrError::NotFound(_))),
                    Err(MonarrError::Parse(_) | MonarrError::NotFound(_)),
                ) => {
                    return Err(e);
                }
                (Ok(()), Ok(())) => {
                    let mid_slice = &batch[1..batch.len() - 1];
                    return Ok(2 + self
                        .bisect_slice_iterative(
                            machine_id,
                            collection_rating_key,
                            enc_col,
                            mid_slice,
                        )
                        .await?);
                }
                (Ok(()), Err(e @ (MonarrError::Parse(_) | MonarrError::NotFound(_)))) => {
                    warn!(
                        collection_rating_key,
                        rating_key = %batch[batch.len() - 1],
                        error = %e,
                        "skipping stale/rejected Plex ratingKey during collection update"
                    );
                    let mid_slice = &batch[1..batch.len() - 1];
                    return Ok(1 + self
                        .bisect_slice_iterative(
                            machine_id,
                            collection_rating_key,
                            enc_col,
                            mid_slice,
                        )
                        .await?);
                }
                (Err(e @ (MonarrError::Parse(_) | MonarrError::NotFound(_))), Ok(())) => {
                    warn!(
                        collection_rating_key,
                        rating_key = %batch[0],
                        error = %e,
                        "skipping stale/rejected Plex ratingKey during collection update"
                    );
                    let mid_slice = &batch[1..batch.len() - 1];
                    return Ok(1 + self
                        .bisect_slice_iterative(
                            machine_id,
                            collection_rating_key,
                            enc_col,
                            mid_slice,
                        )
                        .await?);
                }
                (Err(e), _) | (_, Err(e)) => return Err(e),
            }
        }
        let added = self
            .bisect_slice_iterative(machine_id, collection_rating_key, enc_col, batch)
            .await?;
        if added == 0 {
            return Err(batch_err);
        }
        Ok(added)
    }

    async fn bisect_slice_iterative(
        &self,
        machine_id: &str,
        collection_rating_key: &str,
        enc_col: &str,
        initial: &[String],
    ) -> Result<usize> {
        if initial.is_empty() {
            return Ok(0);
        }
        let mut stack: Vec<&[String]> = vec![initial];
        let mut added = 0usize;
        while let Some(slice) = stack.pop() {
            if slice.is_empty() {
                continue;
            }
            match self
                .put_collection_items_batch(machine_id, enc_col, slice)
                .await
            {
                Ok(()) => added += slice.len(),
                Err(e @ (MonarrError::Parse(_) | MonarrError::NotFound(_))) => {
                    if slice.len() == 1 {
                        warn!(
                            collection_rating_key,
                            rating_key = %slice[0],
                            error = %e,
                            "skipping stale/rejected Plex ratingKey during collection update"
                        );
                    } else {
                        let mid = slice.len() / 2;
                        let (left, right) = slice.split_at(mid);
                        stack.push(right);
                        stack.push(left);
                    }
                }
                Err(e) => return Err(e),
            }
        }
        Ok(added)
    }

    /// Remove a single item from a Plex collection without touching other collections on that item.
    pub async fn remove_item_from_collection(
        &self,
        collection_rating_key: &str,
        item_rating_key: &str,
    ) -> Result<()> {
        let enc_col = utf8_percent_encode(collection_rating_key, NON_ALPHANUMERIC).to_string();
        let enc_item = utf8_percent_encode(item_rating_key, NON_ALPHANUMERIC).to_string();
        let path = format!("/library/collections/{enc_col}/items/{enc_item}");
        self.send_method(Method::DELETE, &path, &[], None).await?;
        Ok(())
    }

    /// Delete a Kometa-managed Plex collection (e.g. when `delete_if_empty` triggers).
    pub async fn delete_collection(&self, collection_rating_key: &str) -> Result<()> {
        let enc_col = utf8_percent_encode(collection_rating_key, NON_ALPHANUMERIC).to_string();
        let path = format!("/library/collections/{enc_col}");
        self.send_method(Method::DELETE, &path, &[], None).await?;
        Ok(())
    }

    /// Update collection presentation metadata (`summary`, `sort_title`, `collectionMode`, `collectionSort`).
    pub async fn update_collection_metadata(
        &self,
        collection_rating_key: &str,
        summary: Option<&str>,
        sort_title: Option<&str>,
        collection_mode: Option<i32>,
        collection_sort: Option<i32>,
    ) -> Result<()> {
        let enc_col = utf8_percent_encode(collection_rating_key, NON_ALPHANUMERIC).to_string();
        let mut meta_qs = Vec::new();
        if let Some(s) = summary {
            meta_qs.push(format!(
                "summary={}&summary.locked=1",
                utf8_percent_encode(s, NON_ALPHANUMERIC)
            ));
        }
        if let Some(st) = sort_title {
            meta_qs.push(format!(
                "titleSort={}&titleSort.locked=1",
                utf8_percent_encode(st, NON_ALPHANUMERIC)
            ));
        }
        if !meta_qs.is_empty() {
            let path = format!("/library/collections/{enc_col}?{}", meta_qs.join("&"));
            self.send_method(Method::PUT, &path, &[], None).await?;
        }
        let mut pref_qs = Vec::new();
        if let Some(mode) = collection_mode {
            pref_qs.push(format!("collectionMode={mode}"));
        }
        if let Some(sort) = collection_sort {
            pref_qs.push(format!("collectionSort={sort}"));
        }
        if !pref_qs.is_empty() {
            let path = format!("/library/metadata/{enc_col}/prefs?{}", pref_qs.join("&"));
            self.send_method(Method::PUT, &path, &[], None).await?;
        }
        Ok(())
    }

    /// Sync labels on a Plex collection (`type=18`).
    pub async fn sync_collection_labels(
        &self,
        section_key: &str,
        collection_rating_key: &str,
        labels: &[String],
    ) -> Result<()> {
        self.sync_item_labels(section_key, 18, collection_rating_key, labels)
            .await
    }

    /// List Plex playlists.
    pub async fn list_playlists(&self) -> Result<Vec<PlexPlaylistInfo>> {
        let mut out = Vec::new();
        let mut start = 0usize;
        for page_idx in 0..PLEX_MAX_PAGES {
            let resp = self
                .send_checked_heavy(
                    "/playlists",
                    &[
                        ("X-Plex-Container-Start", start.to_string()),
                        (
                            "X-Plex-Container-Size",
                            PLEX_COLLECTION_PAGE_SIZE.to_string(),
                        ),
                    ],
                )
                .await?;
            let val: Value = read_bounded_json(resp, PLEX_PAGE_JSON_MAX_BYTES).await?;
            let mc = val.get("MediaContainer").unwrap_or(&val);
            let total_size = mc
                .get("totalSize")
                .or_else(|| mc.get("size"))
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize;
            let meta = mc
                .get("Metadata")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if meta.is_empty() {
                return Ok(out);
            }
            let page_len = meta.len();
            for m in &meta {
                if let Some(info) = parse_playlist_info(m) {
                    out.push(info);
                }
            }
            start = start.saturating_add(page_len);
            if page_len < PLEX_COLLECTION_PAGE_SIZE || (total_size > 0 && start >= total_size) {
                return Ok(out);
            }
            if page_idx + 1 == PLEX_MAX_PAGES {
                return Err(MonarrError::Policy(
                    "plex list_playlists exceeded maximum page limit".into(),
                ));
            }
        }
        Ok(out)
    }

    /// List member `ratingKey`s in a Plex playlist.
    pub async fn playlist_items(&self, playlist_rating_key: &str) -> Result<Vec<String>> {
        let enc_pl = utf8_percent_encode(playlist_rating_key, NON_ALPHANUMERIC).to_string();
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        let mut start = 0usize;
        for page_idx in 0..PLEX_MAX_PAGES {
            let path = format!("/playlists/{enc_pl}/items");
            let resp = self
                .send_checked_heavy(
                    &path,
                    &[
                        ("X-Plex-Container-Start", start.to_string()),
                        (
                            "X-Plex-Container-Size",
                            PLEX_COLLECTION_PAGE_SIZE.to_string(),
                        ),
                    ],
                )
                .await?;
            let val: Value = read_bounded_json(resp, PLEX_PAGE_JSON_MAX_BYTES).await?;
            let mc = val.get("MediaContainer").unwrap_or(&val);
            let total_size = mc
                .get("totalSize")
                .or_else(|| mc.get("size"))
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize;
            let meta = mc
                .get("Metadata")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if meta.is_empty() {
                return Ok(out);
            }
            let page_len = meta.len();
            for m in &meta {
                if let Some(rk) = json_rating_key(m) {
                    if seen.insert(rk.clone()) {
                        out.push(rk);
                    }
                }
            }
            start = start.saturating_add(page_len);
            if page_len < PLEX_COLLECTION_PAGE_SIZE || (total_size > 0 && start >= total_size) {
                return Ok(out);
            }
            if page_idx + 1 == PLEX_MAX_PAGES {
                return Err(MonarrError::Policy(
                    "plex playlist_items exceeded maximum page limit".into(),
                ));
            }
        }
        Ok(out)
    }

    /// Create a Plex playlist with chunked `initial_rating_keys` (<= 50/call).
    pub async fn create_playlist(
        &self,
        machine_id: &str,
        title: &str,
        playlist_type: &str,
        initial_rating_keys: &[String],
    ) -> Result<PlexPlaylistInfo> {
        let mut seen = HashSet::with_capacity(initial_rating_keys.len());
        let mut clean_keys = Vec::with_capacity(initial_rating_keys.len());
        for rk in initial_rating_keys {
            let trimmed = rk.trim();
            if !trimmed.is_empty() && seen.insert(trimmed) {
                clean_keys.push(trimmed.to_string());
            }
        }
        let enc_title = utf8_percent_encode(title, NON_ALPHANUMERIC).to_string();
        let enc_type = utf8_percent_encode(playlist_type, NON_ALPHANUMERIC).to_string();
        let mut chunks = clean_keys.chunks(PLEX_COLLECTION_BATCH_SIZE);
        let first_batch = chunks.next().unwrap_or(&[]);
        let mut path = format!("/playlists?type={enc_type}&title={enc_title}&smart=0");
        if !first_batch.is_empty() {
            let uri = build_plex_metadata_uri(machine_id, first_batch);
            let enc_uri = utf8_percent_encode(&uri, PLEX_QUERY_UNRESERVED).to_string();
            path.push_str(&format!("&uri={enc_uri}"));
        }
        let resp = self.send_method(Method::POST, &path, &[], None).await?;
        let val: Value = read_bounded_json(resp, PLEX_SMALL_RESPONSE_MAX_BYTES).await?;
        let mut info = val
            .pointer("/MediaContainer/Metadata/0")
            .and_then(parse_playlist_info)
            .ok_or_else(|| {
                MonarrError::Parse("create_playlist response missing Metadata[0]".into())
            })?;
        let mut actual_count = first_batch.len() as u64;
        for batch in chunks {
            actual_count = actual_count.saturating_add(
                self.add_items_to_playlist(machine_id, &info.rating_key, batch)
                    .await? as u64,
            );
        }
        info.leaf_count = if info.leaf_count > 0 && actual_count == clean_keys.len() as u64 {
            info.leaf_count
        } else {
            actual_count
        };
        Ok(info)
    }

    pub async fn add_items_to_playlist(
        &self,
        machine_id: &str,
        playlist_rating_key: &str,
        rating_keys: &[String],
    ) -> Result<usize> {
        if rating_keys.is_empty() {
            return Ok(0);
        }
        let enc_pl = utf8_percent_encode(playlist_rating_key, NON_ALPHANUMERIC).to_string();
        let mut added = 0usize;
        for batch in rating_keys.chunks(PLEX_COLLECTION_BATCH_SIZE) {
            let uri = build_plex_metadata_uri(machine_id, batch);
            let enc_uri = utf8_percent_encode(&uri, PLEX_QUERY_UNRESERVED).to_string();
            let path = format!("/playlists/{enc_pl}/items?uri={enc_uri}");
            self.send_method(Method::PUT, &path, &[], None).await?;
            added += batch.len();
        }
        Ok(added)
    }

    pub async fn clear_playlist(&self, playlist_rating_key: &str) -> Result<()> {
        let enc_pl = utf8_percent_encode(playlist_rating_key, NON_ALPHANUMERIC).to_string();
        let path = format!("/playlists/{enc_pl}/items");
        self.send_method(Method::DELETE, &path, &[], None).await?;
        Ok(())
    }

    pub async fn delete_playlist(&self, playlist_rating_key: &str) -> Result<()> {
        let enc_pl = utf8_percent_encode(playlist_rating_key, NON_ALPHANUMERIC).to_string();
        let path = format!("/playlists/{enc_pl}");
        self.send_method(Method::DELETE, &path, &[], None).await?;
        Ok(())
    }

    /// Fetch detailed Plex metadata for a single item (`GET /library/metadata/{rating_key}`).
    pub async fn get_metadata_detail(&self, rating_key: &str) -> Result<PlexMetadataDetail> {
        let enc_rk = utf8_percent_encode(rating_key, NON_ALPHANUMERIC).to_string();
        let path = format!("/library/metadata/{enc_rk}");
        let resp = self.send_checked(&path, &[]).await?;
        let val: Value = read_bounded_json(resp, PLEX_SMALL_RESPONSE_MAX_BYTES).await?;
        let m = val.pointer("/MediaContainer/Metadata/0").ok_or_else(|| {
            MonarrError::NotFound(format!("plex metadata '{rating_key}' not found"))
        })?;
        parse_metadata_detail(m).ok_or_else(|| {
            MonarrError::Parse(format!(
                "failed to parse metadata detail for '{rating_key}'"
            ))
        })
    }

    /// Apply declarative metadata overrides (or mass rating/genre/content-rating updates) to a Plex item.
    pub async fn update_item_metadata(
        &self,
        section_key: &str,
        plex_type: u8,
        rating_key: &str,
        update: &PlexMetadataUpdate,
    ) -> Result<()> {
        let enc_sec = utf8_percent_encode(section_key, NON_ALPHANUMERIC).to_string();
        let enc_rk = utf8_percent_encode(rating_key, NON_ALPHANUMERIC).to_string();
        let mut qs = vec![format!("type={plex_type}"), format!("id={enc_rk}")];
        let lock = if update.lock_fields { "1" } else { "0" };
        if let Some(ref v) = update.title {
            qs.push(format!(
                "title.value={}&title.locked={lock}",
                utf8_percent_encode(v, NON_ALPHANUMERIC)
            ));
        }
        if let Some(ref v) = update.sort_title {
            qs.push(format!(
                "titleSort.value={}&titleSort.locked={lock}",
                utf8_percent_encode(v, NON_ALPHANUMERIC)
            ));
        }
        if let Some(ref v) = update.original_title {
            qs.push(format!(
                "originalTitle.value={}&originalTitle.locked={lock}",
                utf8_percent_encode(v, NON_ALPHANUMERIC)
            ));
        }
        if let Some(ref v) = update.summary {
            qs.push(format!(
                "summary.value={}&summary.locked={lock}",
                utf8_percent_encode(v, NON_ALPHANUMERIC)
            ));
        }
        if let Some(ref v) = update.tagline {
            qs.push(format!(
                "tagline.value={}&tagline.locked={lock}",
                utf8_percent_encode(v, NON_ALPHANUMERIC)
            ));
        }
        if let Some(ref v) = update.content_rating {
            qs.push(format!(
                "contentRating.value={}&contentRating.locked={lock}",
                utf8_percent_encode(v, NON_ALPHANUMERIC)
            ));
        }
        if let Some(v) = update.rating {
            qs.push(format!("rating.value={v:.1}&rating.locked={lock}"));
        }
        if let Some(v) = update.audience_rating {
            qs.push(format!(
                "audienceRating.value={v:.1}&audienceRating.locked={lock}"
            ));
        }
        if let Some(ref v) = update.studio {
            qs.push(format!(
                "studio.value={}&studio.locked={lock}",
                utf8_percent_encode(v, NON_ALPHANUMERIC)
            ));
        }
        if let Some(ref genres) = update.genres {
            if genres.is_empty() {
                qs.push("genre[].tag.tag=".to_string());
            } else {
                for (i, g) in genres.iter().enumerate() {
                    qs.push(format!(
                        "genre[{i}].tag.tag={}",
                        utf8_percent_encode(g, NON_ALPHANUMERIC)
                    ));
                }
            }
            qs.push(format!("genre.locked={lock}"));
        }
        let mut removed_labels: Vec<String> = Vec::new();
        if let Some(ref labels) = update.labels {
            // PMS 1.41+ (verified live on 1.43.5) treats `label[i].tag.tag` as append-only
            // and ignores repeated `label[].tag.tag-=` params in one request, keeping only
            // the last. Diff against current labels and issue one removal PUT per stale tag.
            let existing_labels = self.get_metadata_detail(rating_key).await?.labels;
            let mut desired: Vec<String> = Vec::new();
            for raw in labels {
                let trimmed = raw.trim();
                if !trimmed.is_empty() && !desired.iter().any(|d| d.eq_ignore_ascii_case(trimmed)) {
                    desired.push(trimmed.to_string());
                }
            }
            for old in existing_labels {
                let trimmed = old.trim();
                if !trimmed.is_empty()
                    && !desired.iter().any(|d| d.eq_ignore_ascii_case(trimmed))
                    && !removed_labels
                        .iter()
                        .any(|r| r.eq_ignore_ascii_case(trimmed))
                {
                    removed_labels.push(trimmed.to_string());
                }
            }
            if !desired.is_empty() {
                for (i, l) in desired.iter().enumerate() {
                    qs.push(format!(
                        "label[{i}].tag.tag={}",
                        utf8_percent_encode(l, NON_ALPHANUMERIC)
                    ));
                }
                qs.push(format!("label.locked={lock}"));
            } else if removed_labels.is_empty() {
                qs.push(format!("label.locked={lock}"));
            }
        }
        if qs.len() > 2 {
            let path = format!("/library/sections/{enc_sec}/all?{}", qs.join("&"));
            self.send_method(Method::PUT, &path, &[], None).await?;
        }
        for old in removed_labels {
            let del_path = format!(
                "/library/sections/{enc_sec}/all?type={plex_type}&id={enc_rk}&label[].tag.tag-={}&label.locked={lock}",
                utf8_percent_encode(&old, NON_ALPHANUMERIC)
            );
            self.send_method(Method::PUT, &del_path, &[], None).await?;
        }
        Ok(())
    }

    /// Non-destructively add labels to an item by merging with `existing_labels`.
    pub async fn add_item_labels(
        &self,
        section_key: &str,
        plex_type: u8,
        rating_key: &str,
        existing_labels: &[String],
        add_labels: &[String],
    ) -> Result<()> {
        let mut merged = existing_labels.to_vec();
        for lbl in add_labels {
            let trimmed = lbl.trim();
            if !trimmed.is_empty() && !merged.iter().any(|e| e.eq_ignore_ascii_case(trimmed)) {
                merged.push(trimmed.to_string());
            }
        }
        self.sync_item_labels(section_key, plex_type, rating_key, &merged)
            .await
    }

    /// Sync exact label set on a Plex item (`label[i].tag.tag` + `label.locked=1`).
    pub async fn sync_item_labels(
        &self,
        section_key: &str,
        plex_type: u8,
        rating_key: &str,
        labels: &[String],
    ) -> Result<()> {
        let update = PlexMetadataUpdate {
            labels: Some(labels.to_vec()),
            lock_fields: true,
            ..Default::default()
        };
        self.update_item_metadata(section_key, plex_type, rating_key, &update)
            .await
    }

    /// Split merged duplicate media items in Plex (`PUT /library/metadata/{rk}/split`).
    pub async fn split_duplicates(&self, rating_key: &str) -> Result<()> {
        let enc_rk = utf8_percent_encode(rating_key, NON_ALPHANUMERIC).to_string();
        let path = format!("/library/metadata/{enc_rk}/split");
        self.send_method(Method::PUT, &path, &[], None).await?;
        Ok(())
    }

    /// Upload a JPEG/PNG/WebP poster (`POST /library/metadata/{rk}/posters`) and read back
    /// the resulting active `thumb` path for change-detection.
    pub async fn upload_poster(
        &self,
        rating_key: &str,
        bytes: Vec<u8>,
        content_type: &str,
    ) -> Result<Option<String>> {
        if bytes.is_empty() || bytes.len() > MAX_ARTWORK_BYTES {
            return Err(MonarrError::Parse(
                "poster upload payload is empty or exceeds 10 MiB limit".into(),
            ));
        }
        let detected_ct = validate_image_magic(&bytes).ok_or_else(|| {
            MonarrError::Parse("poster upload payload failed image magic check".into())
        })?;
        let _ = content_type;
        let enc_rk = utf8_percent_encode(rating_key, NON_ALPHANUMERIC).to_string();
        let upload_path = format!("/library/metadata/{enc_rk}/posters");
        self.send_method_with_timeout(
            Method::POST,
            &upload_path,
            &[],
            Some((bytes, detected_ct)),
            PLEX_HEAVY_TIMEOUT,
        )
        .await?;

        let thumb_query = format!("/library/metadata/{enc_rk}?includeFields=thumb");
        match self.send_checked(&thumb_query, &[]).await {
            Ok(resp) => {
                let val: Value = read_bounded_json(resp, PLEX_SMALL_RESPONSE_MAX_BYTES)
                    .await
                    .unwrap_or(Value::Null);
                let thumb = val
                    .pointer("/MediaContainer/Metadata/0/thumb")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned);
                Ok(thumb)
            }
            Err(_) => Ok(None),
        }
    }

    /// List available posters for a Plex item (`GET /library/metadata/{rk}/posters`).
    pub async fn list_posters(&self, rating_key: &str) -> Result<Vec<PlexPosterInfo>> {
        let enc_rk = utf8_percent_encode(rating_key, NON_ALPHANUMERIC).to_string();
        let path = format!("/library/metadata/{enc_rk}/posters");
        let resp = self.send_checked(&path, &[]).await?;
        let val: Value = read_bounded_json(resp, PLEX_SMALL_RESPONSE_MAX_BYTES).await?;
        let photos = val
            .pointer("/MediaContainer/Photo")
            .or_else(|| val.pointer("/MediaContainer/Metadata"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        Ok(photos.iter().filter_map(parse_poster_info).collect())
    }

    /// Select an existing poster key/URL for a Plex item (`PUT /library/metadata/{rk}/poster`).
    pub async fn select_poster(&self, rating_key: &str, poster_url: &str) -> Result<()> {
        let trimmed = poster_url.trim();
        if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
            return Err(MonarrError::Policy("invalid plex poster_url".into()));
        }
        if trimmed.starts_with('/') {
            if trimmed.starts_with("//")
                || trimmed.contains(['%', '?', '#', '\\'])
                || trimmed
                    .split('/')
                    .skip(1)
                    .any(|seg| seg.is_empty() || seg == "." || seg == "..")
                || !trimmed.starts_with("/library/")
            {
                return Err(MonarrError::Policy(
                    "invalid server-relative plex poster_url".into(),
                ));
            }
        } else {
            let parsed = validate_http_url_with_policy(trimmed, IpScopePolicy::PublicOnly)
                .map_err(|e| MonarrError::Policy(format!("unsafe plex poster_url: {e}")))?;
            if !parsed.username().is_empty()
                || parsed.password().is_some()
                || parsed.fragment().is_some()
            {
                return Err(MonarrError::Policy(
                    "plex poster_url must not contain credentials or fragment".into(),
                ));
            }
        }
        let enc_rk = utf8_percent_encode(rating_key, NON_ALPHANUMERIC).to_string();
        let enc_url = utf8_percent_encode(trimmed, NON_ALPHANUMERIC).to_string();
        let path = format!("/library/metadata/{enc_rk}/poster?url={enc_url}");
        self.send_method(Method::PUT, &path, &[], None).await?;
        Ok(())
    }

    pub async fn open_event_stream(&self) -> Result<Response> {
        let url = format!("{}/:/eventsource/notifications", self.base_url);
        let req = self
            .stream_http
            .get(&url)
            .header("Accept", "text/event-stream")
            .header("X-Plex-Product", "Monarr")
            .header("X-Plex-Version", env!("CARGO_PKG_VERSION"))
            .header("X-Plex-Client-Identifier", &self.client_id)
            .header("X-Plex-Platform", "Rust")
            .header("X-Plex-Token", self.token.expose_secret());
        let resp = req.send().await.map_err(|e| {
            MonarrError::Network(format!(
                "plex SSE connect failed: {}",
                redact_error(&e.without_url())
            ))
        })?;
        let status = resp.status();
        if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
            return Err(MonarrError::Policy(format!(
                "plex SSE rejected (HTTP {})",
                status.as_u16()
            )));
        }
        if !status.is_success() {
            return Err(MonarrError::Network(format!(
                "plex SSE HTTP {}",
                status.as_u16()
            )));
        }
        Ok(resp)
    }

    /// Fetch configured Plex Live TV DVRs (`GET /livetv/dvrs`) and trigger
    /// `POST /livetv/dvrs/{key}/reloadGuide` for each DVR.
    ///
    /// Returns the number of DVRs reloaded, handling 0 configured DVRs gracefully.
    pub async fn reload_dvr_guide(&self) -> Result<usize> {
        let resp = self.send_checked("/livetv/dvrs", &[]).await?;
        let text = read_bounded_text(resp, PLEX_SMALL_RESPONSE_MAX_BYTES).await?;

        let keys = parse_plex_dvr_keys(&text)?;
        if keys.is_empty() {
            return Ok(0);
        }

        let mut reloaded = 0usize;
        for key in keys {
            if key.is_empty() || key.contains('/') || key.contains('\\') || key.contains("..") {
                continue;
            }
            let enc = utf8_percent_encode(&key, NON_ALPHANUMERIC).to_string();
            let path = format!("/livetv/dvrs/{enc}/reloadGuide");
            self.send_method(Method::POST, &path, &[], None).await?;
            reloaded += 1;
        }
        Ok(reloaded)
    }

    pub async fn fetch_item(&self, section_key: &str, rating_key: &str) -> Result<PlexMediaItem> {
        let rk = validate_rating_key(rating_key)?;
        let enc_rk = utf8_percent_encode(rk, NON_ALPHANUMERIC).to_string();
        let path = format!("/library/metadata/{enc_rk}?includeGuids=1&includeLocations=1");
        let resp = self.send_checked(&path, &[]).await?;
        let val: Value = read_bounded_json(resp, PLEX_SMALL_RESPONSE_MAX_BYTES).await?;
        let m = val
            .pointer("/MediaContainer/Metadata/0")
            .ok_or_else(|| MonarrError::NotFound(format!("plex metadata '{rk}' not found")))?;
        let sec = if section_key.trim().is_empty() {
            json_key_field(m, "librarySectionID").unwrap_or_default()
        } else {
            section_key.trim().to_string()
        };
        parse_metadata_item(m, &sec)
            .ok_or_else(|| MonarrError::Parse(format!("failed to parse plex item '{rk}'")))
    }

    pub async fn search_matches(
        &self,
        rating_key: &str,
        title: Option<&str>,
        year: Option<u16>,
        agent: Option<&str>,
    ) -> Result<Vec<PlexMatchCandidate>> {
        let rk = validate_rating_key(rating_key)?;
        let enc_rk = utf8_percent_encode(rk, NON_ALPHANUMERIC).to_string();
        let mut qs = vec!["manual=1".to_string()];
        if let Some(t) = title.map(str::trim).filter(|s| !s.is_empty()) {
            let clean = validate_match_name(t)?;
            qs.push(format!(
                "title={}",
                utf8_percent_encode(clean, PLEX_QUERY_UNRESERVED)
            ));
        }
        if let Some(y) = year.filter(|&y| y > 0) {
            qs.push(format!("year={y}"));
        }
        if let Some(a) = agent.map(str::trim).filter(|s| !s.is_empty()) {
            let clean = validate_match_guid(a)?;
            qs.push(format!(
                "agent={}",
                utf8_percent_encode(clean, PLEX_QUERY_UNRESERVED)
            ));
        }
        let path = format!("/library/metadata/{enc_rk}/matches?{}", qs.join("&"));
        let resp = self.send_checked_heavy(&path, &[]).await?;
        let text = read_bounded_text(resp, PLEX_SMALL_RESPONSE_MAX_BYTES).await?;
        parse_match_candidates(&text)
    }

    pub async fn apply_match(
        &self,
        rating_key: &str,
        guid: &str,
        name: &str,
        year: Option<u16>,
    ) -> Result<()> {
        let rk = validate_rating_key(rating_key)?;
        let clean_guid = validate_match_guid(guid)?;
        let clean_name = validate_match_name(name)?;
        let enc_rk = utf8_percent_encode(rk, NON_ALPHANUMERIC).to_string();
        let mut qs = vec![
            format!(
                "guid={}",
                utf8_percent_encode(clean_guid, PLEX_QUERY_UNRESERVED)
            ),
            format!(
                "name={}",
                utf8_percent_encode(clean_name, PLEX_QUERY_UNRESERVED)
            ),
        ];
        if let Some(y) = year.filter(|&y| y > 0) {
            qs.push(format!("year={y}"));
        }
        let path = format!("/library/metadata/{enc_rk}/match?{}", qs.join("&"));
        self.send_method_with_timeout(Method::PUT, &path, &[], None, PLEX_HEAVY_TIMEOUT)
            .await?;
        Ok(())
    }

    pub async fn refresh_item_metadata(&self, rating_key: &str) -> Result<()> {
        let rk = validate_rating_key(rating_key)?;
        let enc_rk = utf8_percent_encode(rk, NON_ALPHANUMERIC).to_string();
        let path = format!("/library/metadata/{enc_rk}/refresh");
        self.send_method(Method::PUT, &path, &[], None).await?;
        Ok(())
    }

    pub async fn empty_section_trash(&self, section_key: &str) -> Result<()> {
        let sk = section_key.trim();
        let parsed = sk
            .parse::<u32>()
            .ok()
            .filter(|&k| k > 0 && k.to_string() == sk)
            .ok_or_else(|| MonarrError::Parse("invalid plex section_key".into()))?;
        let path = format!("/library/sections/{parsed}/emptyTrash");
        self.send_method(Method::PUT, &path, &[], None).await?;
        Ok(())
    }
}

fn parse_match_candidates(body: &str) -> Result<Vec<PlexMatchCandidate>> {
    const MAX_MATCH_CANDIDATES: usize = 50;
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
        let results = val
            .pointer("/MediaContainer/SearchResult")
            .or_else(|| val.get("SearchResult"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut out = Vec::with_capacity(results.len().min(MAX_MATCH_CANDIDATES));
        for r in results {
            let Some(guid) = r
                .get("guid")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let Some(name) = r
                .get("name")
                .or_else(|| r.get("title"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let year = r.get("year").and_then(|v| {
                v.as_u64()
                    .and_then(|y| u16::try_from(y).ok())
                    .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u16>().ok()))
            });
            let score = r.get("score").and_then(|v| {
                v.as_i64()
                    .or_else(|| v.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
            });
            let summary = r
                .get("summary")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            let thumb = r
                .get("thumb")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            let source = r
                .get("type")
                .or_else(|| r.get("source"))
                .or_else(|| r.get("lifespanEnded"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            out.push(PlexMatchCandidate {
                guid: guid.to_string(),
                name: name.to_string(),
                year,
                score,
                summary,
                thumb,
                source,
            });
            if out.len() >= MAX_MATCH_CANDIDATES {
                break;
            }
        }
        return Ok(out);
    }

    let mut reader = XmlReader::from_str(trimmed);
    let mut out = Vec::new();
    loop {
        match reader.read_event() {
            Ok(XmlEvent::Start(ref e)) | Ok(XmlEvent::Empty(ref e))
                if e.name().as_ref().eq_ignore_ascii_case(b"SearchResult") =>
            {
                let mut guid = None;
                let mut name = None;
                let mut year = None;
                let mut score = None;
                let mut summary = None;
                let mut thumb = None;
                let mut source = None;
                for attr in e.attributes().flatten() {
                    let raw = attr
                        .normalized_value(quick_xml::XmlVersion::Implicit1_0)
                        .map(|s| s.into_owned())
                        .unwrap_or_else(|_| {
                            String::from_utf8_lossy(attr.value.as_ref()).into_owned()
                        });
                    let val = raw.trim().to_string();
                    if val.is_empty() {
                        continue;
                    }
                    match attr.key.as_ref() {
                        b"guid" => guid = Some(val),
                        b"name" | b"title" if name.is_none() => name = Some(val),
                        b"year" => year = val.parse::<u16>().ok(),
                        b"score" => score = val.parse::<i64>().ok(),
                        b"summary" => summary = Some(val),
                        b"thumb" => thumb = Some(val),
                        b"type" | b"source" if source.is_none() => source = Some(val),
                        _ => {}
                    }
                }
                if let (Some(guid), Some(name)) = (guid, name) {
                    out.push(PlexMatchCandidate {
                        guid,
                        name,
                        year,
                        score,
                        summary,
                        thumb,
                        source,
                    });
                    if out.len() >= MAX_MATCH_CANDIDATES {
                        break;
                    }
                }
            }
            Ok(XmlEvent::Eof) => break,
            Err(e) => return Err(MonarrError::Parse(format!("plex matches XML error: {e}"))),
            _ => {}
        }
    }
    Ok(out)
}

fn parse_plex_dvr_keys(body: &str) -> Result<Vec<String>> {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
        let dvrs = val
            .pointer("/MediaContainer/Dvr")
            .or_else(|| val.get("Dvr"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut keys = Vec::with_capacity(dvrs.len());
        for dvr in dvrs {
            if let Some(k) = dvr.get("key") {
                if let Some(s) = k.as_str() {
                    let s = s.trim();
                    if !s.is_empty() {
                        keys.push(s.to_string());
                    }
                } else if let Some(n) = k.as_i64() {
                    keys.push(n.to_string());
                } else if let Some(n) = k.as_u64() {
                    keys.push(n.to_string());
                }
            }
        }
        return Ok(keys);
    }

    // XML fallback when PMS returns `<MediaContainer><Dvr key="1" .../></MediaContainer>`.
    let mut reader = XmlReader::from_str(trimmed);
    let mut keys = Vec::new();
    loop {
        match reader.read_event() {
            Ok(XmlEvent::Start(ref e)) | Ok(XmlEvent::Empty(ref e))
                if e.name().as_ref().eq_ignore_ascii_case(b"Dvr") =>
            {
                for attr in e.attributes().flatten() {
                    if attr.key.as_ref() == b"key" {
                        let v = String::from_utf8_lossy(attr.value.as_ref())
                            .trim()
                            .to_string();
                        if !v.is_empty() {
                            keys.push(v);
                        }
                    }
                }
            }
            Ok(XmlEvent::Eof) => break,
            Err(e) => return Err(MonarrError::Parse(format!("plex DVR XML error: {e}"))),
            _ => {}
        }
    }
    Ok(keys)
}

fn parse_identity_xml(xml: &str, latency_ms: u64) -> Result<PlexIdentity> {
    let mut reader = XmlReader::from_str(xml);
    let mut machine_identifier = None;
    let mut version = None;
    let mut friendly_name = None;
    loop {
        match reader.read_event() {
            Ok(XmlEvent::Start(ref e)) | Ok(XmlEvent::Empty(ref e))
                if e.name().as_ref() == b"MediaContainer" =>
            {
                for attr in e.attributes().flatten() {
                    let key = attr.key.as_ref();
                    let val = Some(String::from_utf8_lossy(attr.value.as_ref()).into_owned());
                    if key == b"machineIdentifier" {
                        machine_identifier = val;
                    } else if key == b"version" {
                        version = val;
                    } else if key == b"friendlyName" {
                        friendly_name = val;
                    }
                }
                break;
            }
            Ok(XmlEvent::Eof) => break,
            Err(e) => return Err(MonarrError::Parse(format!("plex identity XML error: {e}"))),
            _ => {}
        }
    }
    let mid = machine_identifier.ok_or_else(|| {
        MonarrError::Parse("plex identity response missing machineIdentifier".into())
    })?;
    Ok(PlexIdentity {
        machine_identifier: mid,
        version,
        friendly_name,
        latency_ms,
    })
}

fn epoch_to_utc(v: Option<&Value>) -> Option<DateTime<Utc>> {
    v.and_then(Value::as_i64)
        .and_then(|sec| Utc.timestamp_opt(sec, 0).single())
}

fn parse_metadata_item(m: &Value, section_key: &str) -> Option<PlexMediaItem> {
    let rating_key = json_rating_key(m)?;
    let title = m.get("title").and_then(Value::as_str)?.to_string();
    let item_type = m
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_string();
    let parent_rating_key =
        json_key_field(m, "parentRatingKey").or_else(|| json_key_field(m, "grandparentRatingKey"));
    let year = m
        .get("year")
        .and_then(Value::as_u64)
        .and_then(|y| u16::try_from(y).ok());

    let mut guids = Vec::new();
    if let Some(g) = m.get("guid").and_then(Value::as_str) {
        if !g.is_empty() {
            guids.push(g.to_string());
        }
    }
    if let Some(arr) = m.get("Guid").and_then(Value::as_array) {
        for g in arr {
            if let Some(id) = g.get("id").and_then(Value::as_str) {
                if !id.is_empty() && !guids.contains(&id.to_string()) {
                    guids.push(id.to_string());
                }
            }
        }
    }

    let mut file_paths = Vec::new();
    if let Some(media_arr) = m.get("Media").and_then(Value::as_array) {
        for med in media_arr {
            if let Some(parts) = med.get("Part").and_then(Value::as_array) {
                for p in parts {
                    if let Some(f) = p.get("file").and_then(Value::as_str) {
                        if !f.is_empty() {
                            file_paths.push(f.to_string());
                        }
                    }
                }
            }
        }
    }
    if file_paths.is_empty() {
        if let Some(locs) = m.get("Location").and_then(Value::as_array) {
            for l in locs {
                if let Some(p) = l.get("path").and_then(Value::as_str) {
                    if !p.is_empty() {
                        file_paths.push(p.to_string());
                    }
                }
            }
        }
    }

    Some(PlexMediaItem {
        rating_key,
        section_key: section_key.to_string(),
        item_type,
        parent_rating_key,
        title,
        year,
        guids,
        file_paths,
        thumb_path: m
            .get("thumb")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
        art_path: m.get("art").and_then(Value::as_str).map(ToOwned::to_owned),
        view_count: m.get("viewCount").and_then(Value::as_i64).unwrap_or(0),
        last_viewed_at: epoch_to_utc(m.get("lastViewedAt")),
        added_at: epoch_to_utc(m.get("addedAt")),
    })
}

fn mask_user_label(name: &str, mask: bool) -> String {
    if !mask {
        return name.to_string();
    }
    let mut chars = name.chars();
    match chars.next() {
        Some(first) => format!("{first}***"),
        None => "***".to_string(),
    }
}

// The display parser supplies defaults for missing state, session key and
// decision. Those fallbacks cannot establish that playback has completed.
fn explicit_direct_play(m: &Value) -> bool {
    json_key_field(m, "sessionKey").is_some()
        && json_rating_key(m).is_some()
        && m.pointer("/Player/state").and_then(Value::as_str) == Some("playing")
        && m.get("TranscodeSession").is_none()
        && (m
            .pointer("/Media/0/Part/0/decision")
            .and_then(Value::as_str)
            .is_some_and(|d| {
                d.eq_ignore_ascii_case("directplay") || d.eq_ignore_ascii_case("direct play")
            })
            || finished_local_player(m))
}

// Plex can remove the transport Session and all playback decisions before
// removing the local Player at EOF. Require one original video part and
// agreement at all three duration levels. A missing decision alone is
// insufficient. The observer still requires repeated, fresh, identical polls.
fn finished_local_player(m: &Value) -> bool {
    let Some([media]) = m["Media"].as_array().map(Vec::as_slice) else {
        return false;
    };
    let Some([part]) = media["Part"].as_array().map(Vec::as_slice) else {
        return false;
    };
    let Some(streams) = part["Stream"].as_array() else {
        return false;
    };
    let clean = |row: &Value| {
        [
            "decision",
            "videoDecision",
            "audioDecision",
            "TranscodeSession",
        ]
        .iter()
        .all(|field| row.get(*field).is_none())
    };
    m.get("Session").is_none()
        && m["Player"]["local"] == true
        && m["Player"]["relayed"] == false
        && m["duration"].as_u64().is_some_and(|d| d > 0)
        && m["viewOffset"] == m["duration"]
        && media["duration"] == m["duration"]
        && part["duration"] == m["duration"]
        && part["size"].as_u64().is_some_and(|s| s > 0)
        && part["key"]
            .as_str()
            .is_some_and(|k| k.starts_with("/library/parts/"))
        && media["container"].as_str().is_some_and(|s| !s.is_empty())
        && media["container"] == part["container"]
        && [m, media, part].into_iter().chain(streams).all(clean)
        && streams.iter().any(|s| {
            s["streamType"] == 1 && s["codec"].is_string() && s["codec"] == media["videoCodec"]
        })
        && streams.iter().any(|s| {
            s["streamType"] == 2
                && s["selected"] == true
                && s["codec"].is_string()
                && s["codec"] == media["audioCodec"]
        })
}

fn parse_session_item(m: &Value, mask_usernames: bool, include_ips: bool) -> PlexSessionSummary {
    let rating_key = json_rating_key(m).unwrap_or_default();
    let session_key = json_key_field(m, "sessionKey").unwrap_or_else(|| rating_key.clone());
    let raw_user = m
        .pointer("/User/title")
        .and_then(Value::as_str)
        .unwrap_or("User");
    let player = m
        .pointer("/Player/title")
        .or_else(|| m.pointer("/Player/product"))
        .and_then(Value::as_str)
        .unwrap_or("Plex Client")
        .to_string();
    let platform = m
        .pointer("/Player/platform")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    let state = m
        .pointer("/Player/state")
        .and_then(Value::as_str)
        .unwrap_or("playing")
        .to_string();
    let player_ip = if include_ips {
        m.pointer("/Player/address")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
    } else {
        None
    };

    let ts_session = m.get("TranscodeSession");
    let media_decision = m
        .pointer("/Media/0/Part/0/decision")
        .and_then(Value::as_str);
    let ts_is_copy_only = ts_session.is_some_and(|ts| {
        let v = ts.get("videoDecision").and_then(Value::as_str);
        let a = ts.get("audioDecision").and_then(Value::as_str);
        if v.is_none() && a.is_none() {
            return false;
        }
        let ok_copy = |d: Option<&str>| {
            d.is_none_or(|s| s.eq_ignore_ascii_case("copy") || s.eq_ignore_ascii_case("directplay"))
        };
        ok_copy(v) && ok_copy(a)
    });
    let ts_is_transcode = ts_session.is_some() && !ts_is_copy_only;
    let is_transcode =
        ts_is_transcode || media_decision.is_some_and(|d| d.eq_ignore_ascii_case("transcode"));
    let decision = if is_transcode {
        "Transcode".to_string()
    } else if ts_is_copy_only || media_decision.is_some_and(|d| d.eq_ignore_ascii_case("copy")) {
        "Direct Stream".to_string()
    } else {
        "Direct Play".to_string()
    };

    let transcode_detail = ts_session.map(|ts| {
        let v_dec = ts
            .get("videoDecision")
            .and_then(Value::as_str)
            .unwrap_or("copy");
        let a_dec = ts
            .get("audioDecision")
            .and_then(Value::as_str)
            .unwrap_or("copy");
        let v_codec = ts.get("videoCodec").and_then(Value::as_str).unwrap_or("");
        if v_codec.is_empty() {
            format!("video: {v_dec}, audio: {a_dec}")
        } else {
            format!("video: {v_dec} ({v_codec}), audio: {a_dec}")
        }
    });

    let bitrate_kbps = m
        .pointer("/Session/bandwidth")
        .or_else(|| m.pointer("/Media/0/bitrate"))
        .and_then(Value::as_u64);
    let view_offset_ms = m.get("viewOffset").and_then(Value::as_u64).unwrap_or(0);
    let duration_ms = m.get("duration").and_then(Value::as_u64).unwrap_or(0);
    let progress_pct = if duration_ms > 0 {
        ((view_offset_ms as f64 / duration_ms as f64) * 100.0).clamp(0.0, 100.0)
    } else {
        0.0
    };

    PlexSessionSummary {
        session_key,
        rating_key,
        parent_rating_key: json_key_field(m, "grandparentRatingKey")
            .or_else(|| json_key_field(m, "parentRatingKey")),
        title: m
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("Unknown")
            .to_string(),
        parent_title: m
            .get("parentTitle")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
        grandparent_title: m
            .get("grandparentTitle")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
        item_type: m
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("video")
            .to_string(),
        user: mask_user_label(raw_user, mask_usernames),
        player,
        platform,
        state,
        decision,
        is_transcode,
        transcode_detail,
        bitrate_kbps,
        view_offset_ms,
        duration_ms,
        progress_pct,
        thumb_path: m
            .get("grandparentThumb")
            .or_else(|| m.get("thumb"))
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
        catalog_item_id: None,
        player_ip,
    }
}

fn parse_history_item(m: &Value) -> Option<PlexHistoryItem> {
    let rating_key = json_rating_key(m)?;
    let viewed_at = epoch_to_utc(m.get("viewedAt"))?;
    let account_id = json_key_field(m, "accountID").unwrap_or_else(|| "0".to_string());
    let account_name = m
        .get("account")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("")
        .to_string();
    Some(PlexHistoryItem {
        rating_key,
        parent_rating_key: json_key_field(m, "grandparentRatingKey")
            .or_else(|| json_key_field(m, "parentRatingKey")),
        title: m
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("Unknown")
            .to_string(),
        item_type: m
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("video")
            .to_string(),
        account_id,
        account_name,
        viewed_at,
        thumb_path: m
            .get("thumb")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
    })
}

fn json_key_field(m: &Value, field: &str) -> Option<String> {
    m.get(field).and_then(|v| {
        v.as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| v.as_u64().map(|n| n.to_string()))
    })
}

fn json_rating_key(m: &Value) -> Option<String> {
    json_key_field(m, "ratingKey")
}

fn build_plex_metadata_uri(machine_id: &str, rating_keys: &[String]) -> String {
    let enc_mid = utf8_percent_encode(machine_id, PLEX_QUERY_UNRESERVED);
    let keys_csv = rating_keys
        .iter()
        .map(|k| utf8_percent_encode(k, PLEX_QUERY_UNRESERVED).to_string())
        .collect::<Vec<_>>()
        .join(",");
    format!("server://{enc_mid}/com.plexapp.plugins.library/library/metadata/{keys_csv}")
}

fn extract_tag_titles(m: &Value, key: &str) -> Vec<String> {
    m.get(key)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|t| t.get("tag").and_then(Value::as_str).map(ToOwned::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn parse_collection_info(m: &Value, section_key: &str) -> Option<PlexCollectionInfo> {
    let rating_key = json_rating_key(m)?;
    let title = m.get("title").and_then(Value::as_str)?.to_string();
    let smart = m
        .get("smart")
        .and_then(|v| {
            v.as_bool()
                .or_else(|| v.as_u64().map(|n| n != 0))
                .or_else(|| {
                    v.as_str()
                        .map(|s| s == "1" || s.eq_ignore_ascii_case("true"))
                })
        })
        .unwrap_or(false);
    let child_count = m
        .get("childCount")
        .and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
        })
        .unwrap_or(0);
    let collection_mode = m
        .get("collectionMode")
        .and_then(|v| {
            v.as_i64()
                .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
        })
        .and_then(|n| i32::try_from(n).ok());
    let collection_sort = m
        .get("collectionSort")
        .and_then(|v| {
            v.as_i64()
                .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
        })
        .and_then(|n| i32::try_from(n).ok());
    Some(PlexCollectionInfo {
        rating_key,
        title,
        section_key: m
            .get("librarySectionID")
            .and_then(|v| {
                v.as_str()
                    .map(ToOwned::to_owned)
                    .or_else(|| v.as_u64().map(|n| n.to_string()))
            })
            .unwrap_or_else(|| section_key.to_string()),
        smart,
        child_count,
        summary: m
            .get("summary")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned),
        title_sort: m
            .get("titleSort")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned),
        collection_mode,
        collection_sort,
        thumb_path: m
            .get("thumb")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
        labels: extract_tag_titles(m, "Label"),
    })
}

fn parse_playlist_info(m: &Value) -> Option<PlexPlaylistInfo> {
    let rating_key = json_rating_key(m)?;
    let title = m.get("title").and_then(Value::as_str)?.to_string();
    let playlist_type = m
        .get("playlistType")
        .and_then(Value::as_str)
        .unwrap_or("video")
        .to_string();
    let smart = m
        .get("smart")
        .and_then(|v| v.as_bool().or_else(|| v.as_str().map(|s| s == "1")))
        .unwrap_or(false);
    let leaf_count = m
        .get("leafCount")
        .and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
        })
        .unwrap_or(0);
    Some(PlexPlaylistInfo {
        rating_key,
        title,
        playlist_type,
        smart,
        leaf_count,
        summary: m
            .get("summary")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned),
        thumb_path: m
            .get("thumb")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
    })
}

fn parse_poster_info(m: &Value) -> Option<PlexPosterInfo> {
    let key = m.get("key").and_then(Value::as_str)?.to_string();
    let rating_key = json_rating_key(m).unwrap_or_else(|| key.clone());
    let selected = m
        .get("selected")
        .and_then(|v| v.as_bool().or_else(|| v.as_str().map(|s| s == "1")))
        .unwrap_or(false);
    Some(PlexPosterInfo {
        key,
        rating_key,
        selected,
        thumb: m
            .get("thumb")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
        provider: m
            .get("provider")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
    })
}

fn parse_metadata_detail(m: &Value) -> Option<PlexMetadataDetail> {
    let rating_key = json_rating_key(m)?;
    let title = m.get("title").and_then(Value::as_str)?.to_string();
    Some(PlexMetadataDetail {
        rating_key,
        title,
        sort_title: m
            .get("titleSort")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
        original_title: m
            .get("originalTitle")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
        summary: m
            .get("summary")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
        tagline: m
            .get("tagline")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
        content_rating: m
            .get("contentRating")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
        rating: m.get("rating").and_then(Value::as_f64),
        audience_rating: m.get("audienceRating").and_then(Value::as_f64),
        studio: m
            .get("studio")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
        thumb_path: m
            .get("thumb")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
        art_path: m.get("art").and_then(Value::as_str).map(ToOwned::to_owned),
        labels: extract_tag_titles(m, "Label"),
        genres: extract_tag_titles(m, "Genre"),
        collections: extract_tag_titles(m, "Collection"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn fetch_transcoded_artwork_rejects_traversal_and_protocol_relative_paths() {
        let client = PlexClient::new(
            "http://127.0.0.1:32400",
            SecretString::new("tok"),
            "cid".into(),
        )
        .unwrap();
        for bad in [
            "//evil.example/a.jpg",
            "/library/../etc/passwd",
            "/library/thumb?url=http://evil",
            "/library/thumb#frag",
            "/library/thumb\r\nX-Injected: 1",
            "relative/path",
        ] {
            let err = client
                .fetch_transcoded_artwork(bad, 100, 100)
                .await
                .unwrap_err();
            assert!(
                err.to_string().contains("invalid plex thumb path"),
                "unexpected error for '{bad}': {err}"
            );
        }
    }

    #[tokio::test]
    async fn fetch_transcoded_artwork_streams_over_2_mib_and_rejects_over_10_mib() {
        use axum::{
            body::{Body, Bytes},
            extract::Query,
            http::header,
            routing::get,
            Router,
        };
        use std::collections::HashMap;
        use tokio::net::TcpListener;

        let ok_len = 3 * 1024 * 1024;
        let over_len = MAX_ARTWORK_BYTES + 4096;

        let app = Router::new().without_v07_checks().route(
            "/photo/:/transcode",
            get(move |Query(q): Query<HashMap<String, String>>| async move {
                let target = q.get("url").cloned().unwrap_or_default();
                if target.contains("big-ok") {
                    let mut payload = vec![0u8; ok_len];
                    payload[0..4].copy_from_slice(&[0xFF, 0xD8, 0xFF, 0xE0]);
                    axum::response::Response::builder()
                        .header(header::CONTENT_TYPE, "image/jpeg")
                        .body(Body::from(payload))
                        .unwrap()
                } else {
                    let stream = futures::stream::iter(vec![
                        Ok::<_, std::convert::Infallible>(Bytes::from(vec![0xFFu8; over_len / 2])),
                        Ok(Bytes::from(vec![0x00u8; over_len - (over_len / 2)])),
                    ]);
                    axum::response::Response::builder()
                        .header(header::CONTENT_TYPE, "image/jpeg")
                        .body(Body::from_stream(stream))
                        .unwrap()
                }
            }),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = PlexClient::new(
            &format!("http://{addr}"),
            SecretString::new("tok"),
            "cid".into(),
        )
        .unwrap();

        let (bytes, ct) = client
            .fetch_transcoded_artwork("/library/metadata/1/thumb/big-ok", 342, 513)
            .await
            .unwrap();
        assert_eq!(ct, "image/jpeg");
        assert_eq!(bytes.len(), ok_len);

        let err = client
            .fetch_transcoded_artwork("/library/metadata/2/thumb/too-big", 342, 513)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("10 MiB limit"),
            "unexpected error: {err}"
        );
    }

    #[tokio::test]
    async fn reload_dvr_guide_reloads_all_dvrs_and_handles_zero_gracefully() {
        use axum::{
            extract::Path,
            http::StatusCode,
            routing::{get, post},
            Json, Router,
        };
        use std::sync::{Arc, Mutex};
        use tokio::net::TcpListener;

        let reloaded_keys: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let reloaded_ref = Arc::clone(&reloaded_keys);

        // 1. Mock Plex server with 2 DVRs (string key + numeric key)
        let app_two = Router::new()
            .route(
                "/livetv/dvrs",
                get(|| async {
                    Json(serde_json::json!({
                        "MediaContainer": {
                            "size": 2,
                            "Dvr": [
                                { "key": "1", "lineup": "lineup://tv.plex.providers.epg.xmltv" },
                                { "key": 2, "lineup": "lineup://tv.plex.providers.epg.xmltv" }
                            ]
                        }
                    }))
                }),
            )
            .route(
                "/livetv/dvrs/{key}/reloadGuide",
                post(move |Path(key): Path<String>| {
                    let reloaded_ref = Arc::clone(&reloaded_ref);
                    async move {
                        reloaded_ref.lock().unwrap().push(key);
                        StatusCode::OK
                    }
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app_two).await;
        });

        let client = PlexClient::new(
            &format!("http://{addr}"),
            SecretString::new("tok"),
            "cid".into(),
        )
        .unwrap();

        let count = client.reload_dvr_guide().await.unwrap();
        assert_eq!(count, 2);
        assert_eq!(
            *reloaded_keys.lock().unwrap(),
            vec!["1".to_string(), "2".to_string()]
        );

        // 2. Mock Plex server with 0 DVRs -> Ok(0) gracefully
        let app_zero = Router::new().route(
            "/livetv/dvrs",
            get(|| async { Json(serde_json::json!({ "MediaContainer": { "size": 0 } })) }),
        );
        let listener_zero = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr_zero = listener_zero.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener_zero, app_zero).await;
        });

        let client_zero = PlexClient::new(
            &format!("http://{addr_zero}"),
            SecretString::new("tok"),
            "cid".into(),
        )
        .unwrap();
        assert_eq!(client_zero.reload_dvr_guide().await.unwrap(), 0);
    }

    #[tokio::test]
    async fn collection_put_400_is_non_transient_and_bisects_stale_rating_keys() {
        use axum::{
            extract::{Path, Query},
            http::StatusCode,
            routing::{get, put},
            Json, Router,
        };
        use std::collections::HashMap;
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc, Mutex,
        };
        use tokio::net::TcpListener;

        let put_calls = Arc::new(AtomicUsize::new(0));
        let put_calls_ref = Arc::clone(&put_calls);
        let added_keys: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let added_keys_ref = Arc::clone(&added_keys);

        let app = Router::new()
            .without_v07_checks()
            .route(
                "/library/sections/1/collections",
                get(|| async {
                    Json(serde_json::json!({
                        "MediaContainer": {
                            "Metadata": [
                                { "ratingKey": "20895", "title": "Recently Added", "smart": 1, "childCount": 10 },
                                { "ratingKey": "20896", "title": "Manual", "smart": "0", "childCount": 0 }
                            ]
                        }
                    }))
                }),
            )
            .route(
                "/library/collections/{col}/items",
                put(move |Path(col): Path<String>, Query(q): Query<HashMap<String, String>>| {
                    let put_calls = Arc::clone(&put_calls_ref);
                    let added_keys = Arc::clone(&added_keys_ref);
                    async move {
                        put_calls.fetch_add(1, Ordering::SeqCst);
                        if col == "20895" {
                            return (
                                StatusCode::BAD_REQUEST,
                                "cannot mutate smart collection",
                            );
                        }
                        let uri = q.get("uri").cloned().unwrap_or_default();
                        let keys: Vec<String> = uri
                            .rsplit('/')
                            .next()
                            .unwrap_or("")
                            .split(',')
                            .map(|s| s.to_string())
                            .collect();
                        if keys.iter().any(|k| k == "stale-999") {
                            return (StatusCode::BAD_REQUEST, "invalid metadata ratingKey");
                        }
                        added_keys.lock().unwrap().extend(keys);
                        (StatusCode::OK, "ok")
                    }
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = PlexClient::new(
            &format!("http://{addr}"),
            SecretString::new("tok"),
            "cid".into(),
        )
        .unwrap();

        // 1. parse_collection_info recognizes integer smart=1.
        let cols = client.list_collections("1").await.unwrap();
        assert_eq!(cols.len(), 2);
        assert!(cols[0].smart);
        assert!(!cols[1].smart);

        // 2. Smart/all-rejected collection returns MonarrError::Parse (non-transient) in <= 2 probes.
        put_calls.store(0, Ordering::SeqCst);
        let keys_bad_col: Vec<String> = (1..=10).map(|i| format!("{i}")).collect();
        let err = client
            .add_items_to_collection("mid-1", "20895", &keys_bad_col)
            .await
            .unwrap_err();
        assert!(
            matches!(err, MonarrError::Parse(_)),
            "expected Parse, got {err:?}"
        );
        assert!(err.to_string().contains("cannot mutate smart collection"));
        assert!(
            put_calls.load(Ordering::SeqCst) <= 3,
            "expected fast abort on collection-level 400, got {} calls",
            put_calls.load(Ordering::SeqCst)
        );

        // 3. Single stale key inside batch bisects and adds all valid keys cleanly.
        let mixed = vec![
            "101".into(),
            "102".into(),
            "stale-999".into(),
            "103".into(),
            "104".into(),
        ];
        let added = client
            .add_items_to_collection("mid-1", "20896", &mixed)
            .await
            .unwrap();
        assert_eq!(added, 4);
        let mut recorded = added_keys.lock().unwrap().clone();
        recorded.sort();
        assert_eq!(
            recorded,
            vec!["101".to_string(), "102".into(), "103".into(), "104".into()]
        );
    }

    #[tokio::test]
    async fn fetch_transcoded_artwork_rejects_svg_and_html_spoofed_as_image_jpeg() {
        use axum::{http::header, routing::get, Router};
        use tokio::net::TcpListener;

        let app = Router::new().without_v07_checks().route(
            "/photo/:/transcode",
            get(
                |axum::extract::Query(q): axum::extract::Query<
                    std::collections::HashMap<String, String>,
                >| async move {
                    let target = q.get("url").cloned().unwrap_or_default();
                    let body: &'static [u8] = if target.contains("svg") {
                        b"<svg xmlns=\"http://www.w3.org/2000/svg\"><script>alert(1)</script></svg>"
                    } else {
                        b"<!DOCTYPE html><html><body>not an image</body></html>"
                    };
                    ([(header::CONTENT_TYPE, "image/jpeg")], body)
                },
            ),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = PlexClient::new(
            &format!("http://{addr}"),
            SecretString::new("tok"),
            "cid".into(),
        )
        .unwrap();

        for path in [
            "/library/metadata/1/thumb/evil-svg",
            "/library/metadata/2/thumb/evil-html",
        ] {
            let err = client
                .fetch_transcoded_artwork(path, 342, 513)
                .await
                .unwrap_err();
            assert!(
                err.to_string().contains("magic-byte"),
                "expected magic-byte rejection for {path}: {err}"
            );
        }
    }

    #[tokio::test]
    async fn plex_client_never_follows_redirects_or_leaks_token_to_trap_server() {
        use axum::{
            http::{header, HeaderMap, StatusCode},
            routing::get,
            Router,
        };
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        use tokio::net::TcpListener;

        let trap_hits = Arc::new(AtomicUsize::new(0));
        let trap_hits_srv = Arc::clone(&trap_hits);
        let trap_app = Router::new().route(
            "/steal",
            get(move |headers: HeaderMap| {
                let trap_hits_srv = Arc::clone(&trap_hits_srv);
                async move {
                    if headers.contains_key("X-Plex-Token") {
                        trap_hits_srv.fetch_add(1, Ordering::SeqCst);
                    }
                    StatusCode::OK
                }
            }),
        );
        let trap_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let trap_addr = trap_listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(trap_listener, trap_app).await;
        });

        let redir_app = Router::new().route(
            "/identity",
            get(move || async move {
                (
                    StatusCode::FOUND,
                    [(header::LOCATION, format!("http://{trap_addr}/steal"))],
                    "",
                )
            }),
        );
        let redir_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let redir_addr = redir_listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(redir_listener, redir_app).await;
        });

        let client = PlexClient::new(
            &format!("http://{redir_addr}"),
            SecretString::new("super-secret-plex-token"),
            "cid".into(),
        )
        .unwrap();

        let err = client.identity().await.unwrap_err();
        assert!(err.to_string().contains("302"), "expected 302 abort: {err}");
        assert_eq!(
            trap_hits.load(Ordering::SeqCst),
            0,
            "302 redirect must never forward X-Plex-Token to trap server"
        );
        assert!(
            PlexClient::new(
                "http://169.254.169.254/latest",
                SecretString::new("tok"),
                "cid".into()
            )
            .is_err(),
            "IMDS metadata address must be blocked even for LAN Plex client"
        );
    }

    #[tokio::test]
    async fn plex_client_rejects_oversized_identity_response() {
        let app = axum::Router::new().route(
            "/identity",
            axum::routing::get(|| async {
                let big = vec![b'x'; PLEX_SMALL_RESPONSE_MAX_BYTES + 1024];
                (axum::http::StatusCode::OK, big)
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = PlexClient::new(
            &format!("http://{addr}"),
            SecretString::new("tok"),
            "cid".into(),
        )
        .unwrap();
        let err = client
            .identity()
            .await
            .expect_err("oversized /identity response must be rejected");
        assert!(
            matches!(err, MonarrError::Policy(_)),
            "expected Policy byte-cap error, got {err:?}"
        );
    }

    #[test]
    fn plex_client_rejects_credentials_query_and_fragment_in_base_url() {
        for bad in [
            "http://user:pass@127.0.0.1:32400",
            "http://127.0.0.1:32400?X-Plex-Token=leak",
            "http://127.0.0.1:32400#frag",
        ] {
            assert!(
                PlexClient::new(bad, SecretString::new("tok"), "cid".into()).is_err(),
                "expected rejection for {bad}"
            );
        }
    }

    #[tokio::test]
    async fn fetch_transcoded_artwork_blocks_encoded_traversal_and_select_poster_blocks_ssrf() {
        let client = PlexClient::new(
            "http://127.0.0.1:32400",
            SecretString::new("tok"),
            "cid".into(),
        )
        .unwrap();
        for bad in [
            "/library/metadata/1/%2e./%2e./status/sessions",
            "/library/metadata/1/.%2e/secret",
            "/library/metadata/1/%2f/x",
            "/library/sections/1/refresh",
            "/status/sessions",
        ] {
            let err = client
                .fetch_transcoded_artwork(bad, 100, 100)
                .await
                .unwrap_err();
            assert!(
                err.to_string().contains("invalid plex thumb path"),
                "expected rejection for {bad}, got {err}"
            );
        }
        for bad_poster in [
            "http://169.254.169.254/a.jpg",
            "http://127.0.0.1/a.jpg",
            "//evil.example/a.jpg",
            "/status/sessions",
            "/library/metadata/1/%2e./secret",
        ] {
            assert!(
                client.select_poster("1", bad_poster).await.is_err(),
                "expected select_poster rejection for {bad_poster}"
            );
        }
    }

    #[test]
    fn completed_direct_play_local_player_can_outlive_its_transport_at_eof() {
        let row = serde_json::json!({
            "sessionKey":"s","ratingKey":"r","viewOffset":1000,"duration":1000,
            "Player":{"state":"playing","local":true,"relayed":false},
            "Media":[{"duration":1000,"container":"mkv","videoCodec":"h264","audioCodec":"ac3",
                "Part":[{"key":"/library/parts/12/file.mkv","duration":1000,"size":123,"container":"mkv",
                    "Stream":[{"streamType":1,"codec":"h264"},{"streamType":2,"codec":"ac3","selected":true}]}]}]
        });
        assert!(explicit_direct_play(&row));
        for path in [
            "/viewOffset",
            "/Media/0/duration",
            "/Media/0/Part/0/duration",
            "/Media/0/Part/0/Stream/1/selected",
            "/Player/local",
            "/Player/relayed",
            "/Media/0/Part/0/key",
            "/Media/0/Part/0/size",
        ] {
            let mut incomplete = row.clone();
            *incomplete.pointer_mut(path).unwrap() = Value::Null;
            assert!(!explicit_direct_play(&incomplete), "{path}");
        }
        let mut changed = row.clone();
        changed["Session"] = serde_json::json!({"id":"active"});
        assert!(!explicit_direct_play(&changed));
        let mut changed = row.clone();
        changed["Media"][0]["Part"][0]["Stream"][0]["decision"] = serde_json::json!("transcode");
        assert!(!explicit_direct_play(&changed));
        let mut changed = row;
        changed["viewOffset"] = serde_json::json!(999);
        assert!(!explicit_direct_play(&changed));
    }

    #[test]
    fn completed_direct_play_cannot_rely_on_display_fallbacks() {
        let row = serde_json::json!({
            "sessionKey": 7, "ratingKey": "42", "Player": {"state": "playing"},
            "Media": [{"Part": [{"decision": "directplay"}]}]
        });
        assert!(explicit_direct_play(&row));
        for field in [
            "/sessionKey",
            "/ratingKey",
            "/Player/state",
            "/Media/0/Part/0/decision",
        ] {
            let mut missing = row.clone();
            *missing.pointer_mut(field).unwrap() = Value::Null;
            assert!(!explicit_direct_play(&missing), "{field}");
        }
        let mut copy = row.clone();
        copy["Media"][0]["Part"][0]["decision"] = serde_json::json!("copy");
        assert!(!explicit_direct_play(&copy));
        copy = row;
        copy["TranscodeSession"] = serde_json::json!({"videoDecision":"copy"});
        assert!(!explicit_direct_play(&copy));
    }

    #[test]
    fn parse_session_item_classifies_copy_only_transcode_session_as_direct_stream() {
        let copy_both = serde_json::json!({
            "sessionKey": 7,
            "ratingKey": 42,
            "grandparentRatingKey": 10,
            "title": "Ep",
            "TranscodeSession": { "videoDecision": "copy", "audioDecision": "copy" }
        });
        let s = parse_session_item(&copy_both, false, false);
        assert_eq!(s.rating_key, "42");
        assert_eq!(s.session_key, "7");
        assert_eq!(s.parent_rating_key.as_deref(), Some("10"));
        assert!(!s.is_transcode);
        assert_eq!(s.decision, "Direct Stream");

        let transcode_audio = serde_json::json!({
            "sessionKey": "8",
            "ratingKey": "43",
            "title": "Movie",
            "TranscodeSession": { "videoDecision": "copy", "audioDecision": "transcode" }
        });
        let s2 = parse_session_item(&transcode_audio, false, false);
        assert!(s2.is_transcode);
        assert_eq!(s2.decision, "Transcode");
    }

    #[tokio::test]
    async fn upload_poster_uses_magic_ct_create_collection_dedups_and_suspicion_probe_labels() {
        use axum::{
            extract::Query,
            http::{header, HeaderMap, StatusCode},
            routing::{get, post, put},
            Json, Router,
        };
        use std::sync::{Arc, Mutex};
        use tokio::net::TcpListener;

        let captured_ct = Arc::new(Mutex::new(String::new()));
        let captured_ct_srv = Arc::clone(&captured_ct);
        let captured_label_queries = Arc::new(Mutex::new(Vec::<String>::new()));
        let captured_label_queries_srv = Arc::clone(&captured_label_queries);
        let labels_store = Arc::new(Mutex::new(vec![
            "OldTagA".to_string(),
            "OldTagB".to_string(),
        ]));
        let labels_store_get = Arc::clone(&labels_store);
        let labels_store_put = Arc::clone(&labels_store);

        let app = Router::new()
            .without_v07_checks()
            .route(
                "/library/metadata/{rk}/posters",
                post(move |headers: HeaderMap| {
                    let captured_ct_srv = Arc::clone(&captured_ct_srv);
                    async move {
                        *captured_ct_srv.lock().unwrap() = headers
                            .get(header::CONTENT_TYPE)
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("")
                            .to_string();
                        StatusCode::OK
                    }
                }),
            )
            .route(
                "/library/metadata/{rk}",
                get(move || {
                    let labels_store_get = Arc::clone(&labels_store_get);
                    async move {
                        let label_json: Vec<serde_json::Value> = labels_store_get
                            .lock()
                            .unwrap()
                            .iter()
                            .map(|t| serde_json::json!({ "tag": t }))
                            .collect();
                        Json(serde_json::json!({
                            "MediaContainer": {
                                "Metadata": [{
                                    "ratingKey": "42",
                                    "title": "Test Item",
                                    "thumb": "/library/metadata/1/thumb/2",
                                    "Label": label_json,
                                }]
                            }
                        }))
                    }
                }),
            )
            .route(
                "/library/collections",
                post(|| async {
                    Json(serde_json::json!({
                        "MediaContainer": { "Metadata": [{ "ratingKey": 90, "title": "C", "childCount": 0 }] }
                    }))
                }),
            )
            .route(
                "/library/sections/1/all",
                put(move |Query(q): Query<HashMap<String, String>>| {
                    let captured_label_queries_srv = Arc::clone(&captured_label_queries_srv);
                    let labels_store_put = Arc::clone(&labels_store_put);
                    async move {
                        let mut parts: Vec<String> =
                            q.iter().map(|(k, v)| format!("{k}={v}")).collect();
                        parts.sort();
                        captured_label_queries_srv
                            .lock()
                            .unwrap()
                            .push(parts.join("&"));
                        // Simulate PMS 1.43.5 append + per-tag removal semantics.
                        let mut store = labels_store_put.lock().unwrap();
                        if let Some(rm) = q.get("label[].tag.tag-") {
                            store.retain(|t| !t.eq_ignore_ascii_case(rm));
                        }
                        for (k, v) in &q {
                            if k.starts_with("label[")
                                && k.ends_with("].tag.tag")
                                && !v.is_empty()
                                && !store.iter().any(|t| t.eq_ignore_ascii_case(v))
                            {
                                store.push(v.clone());
                            }
                        }
                        StatusCode::OK
                    }
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = PlexClient::new(
            &format!("http://{addr}"),
            SecretString::new("tok"),
            "cid".into(),
        )
        .unwrap();

        // upload_poster sends magic-verified image/png even when caller spoofs text/html.
        let png = vec![0x89u8, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 0];
        let _ = client.upload_poster("1", png, "text/html").await.unwrap();
        assert_eq!(*captured_ct.lock().unwrap(), "image/png");

        // create_collection deduplicates repeated initial rating keys.
        let col = client
            .create_collection(
                "mid",
                "1",
                1,
                "C",
                &["10".into(), "10".into(), "11".into(), "".into()],
            )
            .await
            .unwrap();
        assert_eq!(col.child_count, 2);

        // PLX-16 verified on live PMS 1.43.5: replace labels by adding desired tags and
        // issuing one `label[].tag.tag-=` PUT per removed tag.
        client
            .sync_item_labels("1", 1, "42", &["NewTag".into()])
            .await
            .unwrap();
        assert_eq!(*labels_store.lock().unwrap(), vec!["NewTag".to_string()]);
        let queries = captured_label_queries.lock().unwrap().clone();
        assert!(
            queries
                .iter()
                .any(|q| q.contains("label[0].tag.tag=NewTag")),
            "queries were: {queries:?}"
        );
        assert!(
            queries
                .iter()
                .any(|q| q.contains("label[].tag.tag-=OldTagA")),
            "queries were: {queries:?}"
        );
        assert!(
            queries
                .iter()
                .any(|q| q.contains("label[].tag.tag-=OldTagB")),
            "queries were: {queries:?}"
        );

        // Clearing labels removes the remaining tag cleanly.
        client.sync_item_labels("1", 1, "42", &[]).await.unwrap();
        assert!(
            labels_store.lock().unwrap().is_empty(),
            "expected labels cleared, got {:?}",
            *labels_store.lock().unwrap()
        );
    }

    #[tokio::test]
    async fn drift_remediation_client_endpoints_and_validators() {
        use axum::{
            extract::{Path as AxumPath, Query},
            routing::{get, put},
            Json, Router,
        };
        use std::sync::{Arc, Mutex};
        use tokio::net::TcpListener;

        let recorded = Arc::new(Mutex::new(Vec::<String>::new()));
        let rec_match = Arc::clone(&recorded);
        let rec_put_match = Arc::clone(&recorded);
        let rec_refresh = Arc::clone(&recorded);
        let rec_trash = Arc::clone(&recorded);
        let xml_mode = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let xml_mode_srv = Arc::clone(&xml_mode);

        let app = Router::new()
            .route(
                "/library/metadata/{rk}",
                get(move |AxumPath(rk): AxumPath<String>| async move {
                    Json(serde_json::json!({
                        "MediaContainer": {
                            "Metadata": [{
                                "ratingKey": rk,
                                "librarySectionID": "6",
                                "type": "show",
                                "title": "Blippi and Meekah",
                                "year": 2022,
                                "Guid": [{ "id": "tvdb://421234" }],
                                "Location": [{ "path": "/data/Library/kids/tv/Blippi and Meekah" }]
                            }]
                        }
                    }))
                }),
            )
            .route(
                "/library/metadata/{rk}/matches",
                get(
                    move |AxumPath(rk): AxumPath<String>,
                          Query(q): Query<HashMap<String, String>>| {
                        let rec_match = Arc::clone(&rec_match);
                        let xml_mode_srv = Arc::clone(&xml_mode_srv);
                        async move {
                            let mut parts: Vec<String> =
                                q.iter().map(|(k, v)| format!("{k}={v}")).collect();
                            parts.sort();
                            rec_match
                                .lock()
                                .unwrap()
                                .push(format!("GET /matches/{rk}?{}", parts.join("&")));
                            if xml_mode_srv.load(std::sync::atomic::Ordering::SeqCst) {
                                return (
                                    StatusCode::OK,
                                    [(reqwest::header::CONTENT_TYPE, "application/xml")],
                                    r#"<MediaContainer><SearchResult guid="plex://show/abc123" name="Blippi &amp; Meekah" year="2022" score="98" summary="Kids show" /></MediaContainer>"#
                                        .to_string(),
                                );
                            }
                            (
                                StatusCode::OK,
                                [(reqwest::header::CONTENT_TYPE, "application/json")],
                                serde_json::json!({
                                    "MediaContainer": {
                                        "SearchResult": [{
                                            "guid": "plex://show/abc123",
                                            "name": "Blippi & Meekah",
                                            "year": 2022,
                                            "score": 98,
                                            "summary": "Kids show",
                                            "thumb": "https://metadata.provider/thumb.jpg"
                                        }]
                                    }
                                })
                                .to_string(),
                            )
                        }
                    },
                ),
            )
            .route(
                "/library/metadata/{rk}/match",
                put(
                    move |AxumPath(rk): AxumPath<String>,
                          Query(q): Query<HashMap<String, String>>| {
                        let rec_put_match = Arc::clone(&rec_put_match);
                        async move {
                            let mut parts: Vec<String> =
                                q.iter().map(|(k, v)| format!("{k}={v}")).collect();
                            parts.sort();
                            rec_put_match
                                .lock()
                                .unwrap()
                                .push(format!("PUT /match/{rk}?{}", parts.join("&")));
                            StatusCode::OK
                        }
                    },
                ),
            )
            .route(
                "/library/metadata/{rk}/refresh",
                put(move |AxumPath(rk): AxumPath<String>| {
                    let rec_refresh = Arc::clone(&rec_refresh);
                    async move {
                        rec_refresh.lock().unwrap().push(format!("PUT /refresh/{rk}"));
                        StatusCode::OK
                    }
                }),
            )
            .route(
                "/library/sections/{sec}/emptyTrash",
                put(move |AxumPath(sec): AxumPath<String>| {
                    let rec_trash = Arc::clone(&rec_trash);
                    async move {
                        rec_trash
                            .lock()
                            .unwrap()
                            .push(format!("PUT /emptyTrash/{sec}"));
                        StatusCode::OK
                    }
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = PlexClient::new(
            &format!("http://{addr}"),
            SecretString::new("tok"),
            "cid".into(),
        )
        .unwrap();

        let fetched = client.fetch_item("", "42").await.unwrap();
        assert_eq!(fetched.section_key, "6");
        assert_eq!(fetched.guids, vec!["tvdb://421234"]);
        assert_eq!(
            fetched.file_paths,
            vec!["/data/Library/kids/tv/Blippi and Meekah"]
        );

        let json_cands = client
            .search_matches("42", Some("Blippi & Meekah"), Some(2022), None)
            .await
            .unwrap();
        assert_eq!(json_cands.len(), 1);
        assert_eq!(json_cands[0].guid, "plex://show/abc123");
        assert_eq!(json_cands[0].score, Some(98));

        xml_mode.store(true, std::sync::atomic::Ordering::SeqCst);
        let xml_cands = client
            .search_matches("42", Some("Blippi"), None, Some("tv.plex.agents.series"))
            .await
            .unwrap();
        assert_eq!(xml_cands.len(), 1);
        assert_eq!(xml_cands[0].name, "Blippi & Meekah");

        client
            .apply_match("42", "plex://show/abc123", "Blippi & Meekah", Some(2022))
            .await
            .unwrap();
        client.refresh_item_metadata("42").await.unwrap();
        client.empty_section_trash("6").await.unwrap();

        let log = recorded.lock().unwrap().clone();
        assert!(log
            .iter()
            .any(|l| l.starts_with("GET /matches/42?") && l.contains("manual=1")));
        assert!(log.iter().any(|l| {
            l == "PUT /match/42?guid=plex://show/abc123&name=Blippi & Meekah&year=2022"
        }));
        assert!(log.iter().any(|l| l == "PUT /refresh/42"));
        assert!(log.iter().any(|l| l == "PUT /emptyTrash/6"));

        assert!(client.fetch_item("1", "../escape").await.is_err());
        assert!(client
            .search_matches("bad/id", None, None, None)
            .await
            .is_err());
        assert!(client
            .apply_match("42", "bad guid", "Name", None)
            .await
            .is_err());
        assert!(client.empty_section_trash("0").await.is_err());
        assert!(client.empty_section_trash("06").await.is_err());
    }
}
