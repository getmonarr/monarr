use chrono::{DateTime, TimeZone, Utc};
use monarr_core::{MonarrError, Result, SecretString};
use monarr_storage::artwork::MAX_ARTWORK_BYTES;
use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
use quick_xml::events::Event as XmlEvent;
use quick_xml::Reader as XmlReader;
use reqwest::{Client, Response, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::time::{Duration, Instant};
use url::Url;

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
        let parsed = Url::parse(&trimmed)
            .map_err(|e| MonarrError::Config(format!("invalid plex.url: {e}")))?;
        if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
            return Err(MonarrError::Config(
                "plex.url must use http:// or https:// with a valid host".into(),
            ));
        }

        let http = Client::builder()
            .user_agent("Monarr/0.1.0")
            .timeout(Duration::from_secs(8))
            .build()
            .map_err(|e| MonarrError::Network(e.to_string()))?;

        let stream_http = Client::builder()
            .user_agent("Monarr/0.1.0")
            .connect_timeout(Duration::from_secs(8))
            .build()
            .map_err(|e| MonarrError::Network(e.to_string()))?;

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
        format!("{}{}", self.base_url, path.split('?').next().unwrap_or(path))
    }

    fn apply_plex_headers(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        req.header("Accept", "application/json")
            .header("X-Plex-Product", "Monarr")
            .header("X-Plex-Version", env!("CARGO_PKG_VERSION"))
            .header("X-Plex-Client-Identifier", &self.client_id)
            .header("X-Plex-Platform", "Rust")
            .header("X-Plex-Token", self.token.expose_secret())
    }

    async fn send_checked(&self, path: &str, extra_headers: &[(&str, String)]) -> Result<Response> {
        let url = format!("{}{}", self.base_url, path);
        let mut req = self.apply_plex_headers(self.http.get(&url));
        for (k, v) in extra_headers {
            req = req.header(*k, v);
        }
        let resp = req.send().await.map_err(|e| {
            MonarrError::Network(format!(
                "plex GET '{}' failed: {e}",
                self.safe_endpoint_for_log(path)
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
            return Err(MonarrError::Network(format!(
                "plex GET '{}' HTTP {}",
                self.safe_endpoint_for_log(path),
                status.as_u16()
            )));
        }
        Ok(resp)
    }

    pub async fn identity(&self) -> Result<PlexIdentity> {
        let started = Instant::now();
        let resp = self.send_checked("/identity", &[]).await?;
        let latency_ms = started.elapsed().as_millis() as u64;
        let text = resp
            .text()
            .await
            .map_err(|e| MonarrError::Network(e.to_string()))?;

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

    pub async fn sections(&self) -> Result<Vec<PlexSection>> {
        let resp = self.send_checked("/library/sections", &[]).await?;
        let val: Value = resp
            .json()
            .await
            .map_err(|e| MonarrError::Parse(format!("invalid plex sections JSON: {e}")))?;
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
            let uuid = d
                .get("uuid")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            let locations = d
                .get("Location")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|l| l.get("path").and_then(Value::as_str).map(ToOwned::to_owned))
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
        let path = format!("/library/sections/{encoded_sec}/all?includeGuids=1");
        let resp = self
            .send_checked(
                &path,
                &[
                    ("X-Plex-Container-Start", start.to_string()),
                    ("X-Plex-Container-Size", size.to_string()),
                ],
            )
            .await?;
        let val: Value = resp
            .json()
            .await
            .map_err(|e| MonarrError::Parse(format!("invalid plex section items JSON: {e}")))?;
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

        let items = meta
            .iter()
            .filter_map(|m| parse_metadata_item(m, section_key))
            .collect();
        Ok(PlexPage { total_size, items })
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

    pub async fn sessions(&self, mask_usernames: bool, include_ips: bool) -> Result<Vec<PlexSessionSummary>> {
        let resp = self.send_checked("/status/sessions", &[]).await?;
        let val: Value = resp
            .json()
            .await
            .map_err(|e| MonarrError::Parse(format!("invalid plex sessions JSON: {e}")))?;
        let meta = val
            .pointer("/MediaContainer/Metadata")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();

        Ok(meta
            .iter()
            .map(|m| parse_session_item(m, mask_usernames, include_ips))
            .collect())
    }

    pub async fn history(
        &self,
        since_epoch: Option<i64>,
        start: usize,
        size: usize,
    ) -> Result<Vec<PlexHistoryItem>> {
        let path = match since_epoch {
            Some(ts) => {
                format!("/status/sessions/history/all?sort=viewedAt:desc&viewedAt%3E={ts}")
            }
            None => "/status/sessions/history/all?sort=viewedAt:desc".to_string(),
        };
        let resp = self
            .send_checked(
                &path,
                &[
                    ("X-Plex-Container-Start", start.to_string()),
                    ("X-Plex-Container-Size", size.to_string()),
                ],
            )
            .await?;
        let val: Value = resp
            .json()
            .await
            .map_err(|e| MonarrError::Parse(format!("invalid plex history JSON: {e}")))?;
        let meta = val
            .pointer("/MediaContainer/Metadata")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        Ok(meta.iter().filter_map(parse_history_item).collect())
    }

    pub async fn fetch_transcoded_artwork(
        &self,
        thumb_path: &str,
        width: u32,
        height: u32,
    ) -> Result<(Vec<u8>, String)> {
        if !thumb_path.starts_with('/')
            || thumb_path.starts_with("//")
            || thumb_path.contains(['?', '#', '\r', '\n', '\0', '\\'])
            || thumb_path
                .split('/')
                .any(|seg| seg == ".." || seg.eq_ignore_ascii_case("%2e%2e"))
        {
            return Err(MonarrError::Parse(
                "invalid plex thumb path (must be clean server-relative path)".into(),
            ));
        }
        let enc_thumb = utf8_percent_encode(thumb_path, NON_ALPHANUMERIC).to_string();
        let path = format!(
            "/photo/:/transcode?width={width}&height={height}&minSize=1&upscale=0&url={enc_thumb}"
        );
        let mut resp = self.send_checked(&path, &[]).await?;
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
            .map_err(|e| MonarrError::Network(e.to_string()))?
        {
            if bytes.len().saturating_add(chunk.len()) > MAX_ARTWORK_BYTES {
                return Err(MonarrError::Parse(
                    "plex artwork exceeds 10 MiB limit".into(),
                ));
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok((bytes, content_type))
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
        let resp = req
            .send()
            .await
            .map_err(|e| MonarrError::Network(format!("plex SSE connect failed: {e}")))?;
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
    let rating_key = m.get("ratingKey").and_then(Value::as_str)?.to_string();
    let title = m.get("title").and_then(Value::as_str)?.to_string();
    let item_type = m
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_string();
    let parent_rating_key = m
        .get("parentRatingKey")
        .or_else(|| m.get("grandparentRatingKey"))
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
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

fn parse_session_item(m: &Value, mask_usernames: bool, include_ips: bool) -> PlexSessionSummary {
    let rating_key = m
        .get("ratingKey")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let session_key = m
        .get("sessionKey")
        .and_then(Value::as_str)
        .unwrap_or(&rating_key)
        .to_string();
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
    let is_transcode = ts_session.is_some()
        || media_decision.is_some_and(|d| d.eq_ignore_ascii_case("transcode"));
    let decision = if is_transcode {
        "Transcode".to_string()
    } else if media_decision.is_some_and(|d| d.eq_ignore_ascii_case("copy")) {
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
        let v_codec = ts
            .get("videoCodec")
            .and_then(Value::as_str)
            .unwrap_or("");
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
        parent_rating_key: m
            .get("grandparentRatingKey")
            .or_else(|| m.get("parentRatingKey"))
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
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
    let rating_key = m.get("ratingKey").and_then(Value::as_str)?.to_string();
    let viewed_at = epoch_to_utc(m.get("viewedAt"))?;
    let account_id = m
        .get("accountID")
        .and_then(|v| {
            v.as_u64()
                .map(|n| n.to_string())
                .or_else(|| v.as_str().map(ToOwned::to_owned))
        })
        .unwrap_or_else(|| "0".to_string());
    let account_name = m
        .get("account")
        .and_then(Value::as_str)
        .unwrap_or("Plex User")
        .to_string();
    Some(PlexHistoryItem {
        rating_key,
        parent_rating_key: m
            .get("grandparentRatingKey")
            .or_else(|| m.get("parentRatingKey"))
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn fetch_transcoded_artwork_rejects_traversal_and_protocol_relative_paths() {
        let client =
            PlexClient::new("http://127.0.0.1:32400", SecretString::new("tok"), "cid".into())
                .unwrap();
        for bad in [
            "//evil.example/a.jpg",
            "/library/../etc/passwd",
            "/library/thumb?url=http://evil",
            "/library/thumb#frag",
            "/library/thumb\r\nX-Injected: 1",
            "relative/path",
        ] {
            let err = client.fetch_transcoded_artwork(bad, 100, 100).await.unwrap_err();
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

        let app = Router::new()
            .without_v07_checks()
            .route(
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
}
