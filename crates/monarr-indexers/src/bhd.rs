use crate::categories::{bhd_categories_param, bhd_native_to_newznab};
use async_trait::async_trait;
use chrono::{DateTime, NaiveDateTime, Utc};
use monarr_core::config::IndexerConfig;
use monarr_core::{
    redact_embedded_urls, IndexerClient, MonarrError, ReleaseCandidate, ResolvedDownloadSpec,
    Result, SearchQuery, SecretString,
};
use reqwest::Client;
use serde_json::Value;
use std::collections::BTreeMap;

const BHD_DEFAULT_BASE_URL: &str = "https://beyond-hd.me";

pub struct BeyondHdAdapter {
    cfg: IndexerConfig,
    http: Client,
}

impl BeyondHdAdapter {
    pub fn new(cfg: IndexerConfig, http: Client) -> Self {
        Self { cfg, http }
    }

    fn base_url(&self) -> &str {
        let trimmed = self.cfg.url.trim().trim_end_matches('/');
        if trimmed.is_empty() {
            BHD_DEFAULT_BASE_URL
        } else {
            trimmed
        }
    }

    fn credentials(&self) -> Result<(&str, Option<&str>)> {
        let api_key = self
            .cfg
            .api_key
            .as_ref()
            .map(|s| s.expose_secret().trim())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                MonarrError::Config(format!(
                    "BeyondHD indexer '{}' requires a non-empty api_key",
                    self.cfg.id
                ))
            })?;
        let rss_key = self
            .cfg
            .passkey
            .as_ref()
            .map(|s| s.expose_secret().trim())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                self.cfg
                    .extra_params
                    .get("rsskey")
                    .or_else(|| self.cfg.extra_params.get("rss_key"))
                    .map(String::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            });
        Ok((api_key, rss_key))
    }

    pub async fn verify_credentials(
        http: &Client,
        api_key: &str,
        rss_key: Option<&str>,
        base_url: Option<&str>,
    ) -> Result<Value> {
        let key = api_key.trim();
        if key.is_empty() {
            return Err(MonarrError::Config(
                "BeyondHD requires a non-empty api_key".to_string(),
            ));
        }
        let rss = rss_key.map(str::trim).filter(|s| !s.is_empty());
        let base = base_url
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.trim_end_matches('/'))
            .unwrap_or(BHD_DEFAULT_BASE_URL);
        let url = format!("{base}/api/torrents/{key}");

        let mut payload = serde_json::Map::new();
        payload.insert("action".to_string(), Value::String("search".to_string()));
        if let Some(r) = rss {
            payload.insert("rsskey".to_string(), Value::String(r.to_string()));
        }

        let mut secrets = vec![key];
        if let Some(r) = rss {
            secrets.push(r);
        }

        let resp = crate::gate::send_req_gated(http.post(&url).json(&Value::Object(payload)), None)
            .await
            .map_err(|e| match e {
                crate::gate::GateSendError::Rejected(_) => e.into_monarr_error("beyond_hd"),
                crate::gate::GateSendError::Transport(msg) => MonarrError::Indexer {
                    indexer: "beyond_hd".to_string(),
                    message: scrub_secrets(
                        &format!("BeyondHD verification failed: {msg}"),
                        &secrets,
                    ),
                },
            })?;

        if !resp.status().is_success() {
            return Err(crate::http_status_error(
                "beyond_hd",
                resp.status(),
                resp.headers(),
                "BeyondHD verification failed with ",
            ));
        }

        let json: Value =
            monarr_kernel::http::read_bounded_json(resp, crate::MAX_INDEXER_RESPONSE_BYTES)
                .await
                .map_err(|e| MonarrError::Indexer {
                    indexer: "beyond_hd".to_string(),
                    message: scrub_secrets(&format!("BeyondHD JSON parse failed: {e}"), &secrets),
                })?;

        let status_code = json
            .get("status_code")
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        if status_code != 1 {
            let msg = json
                .get("status_message")
                .or_else(|| json.get("message"))
                .and_then(|v| v.as_str())
                .unwrap_or("authentication or API error");
            return Err(MonarrError::Indexer {
                indexer: "beyond_hd".to_string(),
                message: scrub_secrets(
                    &format!("BeyondHD verification failed (status_code {status_code}): {msg}"),
                    &secrets,
                ),
            });
        }

        let count = json
            .get("results")
            .and_then(|v| v.as_array())
            .map_or(0, Vec::len);

        Ok(serde_json::json!({
            "ok": true,
            "status_code": 1,
            "results_count": count,
        }))
    }

    pub fn parse_bhd_json(
        indexer_id: &str,
        indexer_name: &str,
        val: &Value,
        secrets: &[&str],
    ) -> Result<Vec<ReleaseCandidate>> {
        let status_code = val.get("status_code").and_then(|v| v.as_i64()).unwrap_or(0);
        if status_code != 1 {
            let msg = val
                .get("status_message")
                .or_else(|| val.get("message"))
                .and_then(|v| v.as_str())
                .unwrap_or("BeyondHD API error");
            return Err(MonarrError::Indexer {
                indexer: indexer_id.to_string(),
                message: scrub_secrets(
                    &format!("BeyondHD error (status_code {status_code}): {msg}"),
                    secrets,
                ),
            });
        }

        let mut out = Vec::new();
        let Some(results) = val.get("results").and_then(|v| v.as_array()) else {
            return Ok(out);
        };

        for item in results {
            let title = item
                .get("name")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .unwrap_or_default()
                .to_string();
            let download_url = item
                .get("download_url")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .unwrap_or_default()
                .to_string();
            if title.is_empty() || download_url.is_empty() {
                continue;
            }

            let info_hash = item
                .get("info_hash")
                .and_then(|v| v.as_str())
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty());
            let size_bytes = item.get("size").and_then(parse_val_u64).unwrap_or(0);
            let seeders = item
                .get("seeders")
                .and_then(parse_val_u64)
                .and_then(|n| u32::try_from(n).ok());
            let leechers = item
                .get("leechers")
                .and_then(parse_val_u64)
                .and_then(|n| u32::try_from(n).ok());

            let is_freeleech = parse_bool_lenient(item.get("freeleech"));
            let is_limited = parse_bool_lenient(item.get("limited"));
            let is_refund = parse_bool_lenient(item.get("refund"));
            let is_internal = parse_bool_lenient(item.get("internal"));

            let mut extra = BTreeMap::new();
            if is_limited {
                extra.insert("limited".to_string(), "true".to_string());
            }
            if is_refund {
                extra.insert("refund".to_string(), "true".to_string());
            }
            if is_internal {
                extra.insert("internal".to_string(), "true".to_string());
            }

            let imdb_id = item
                .get("imdb_id")
                .and_then(parse_val_string)
                .and_then(|s| normalize_imdb(&s));
            let tmdb_id = item
                .get("tmdb_id")
                .and_then(parse_val_u64)
                .filter(|&id| id > 0);
            let published_at = item
                .get("created_at")
                .and_then(|v| v.as_str())
                .and_then(parse_bhd_time);
            let id = item
                .get("id")
                .and_then(parse_val_string)
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());

            let categories = item
                .get("category")
                .and_then(parse_val_string)
                .map(|c| bhd_native_to_newznab(&c))
                .unwrap_or_default();

            out.push(ReleaseCandidate {
                id,
                indexer_id: indexer_id.to_string(),
                indexer_name: indexer_name.to_string(),
                title,
                download_url,
                info_hash,
                size_bytes,
                seeders,
                leechers,
                is_freeleech,
                download_volume_factor: if is_freeleech { 0.0 } else { 1.0 },
                upload_volume_factor: 1.0,
                published_at,
                categories,
                imdb_id,
                tmdb_id,
                tvdb_id: None,
                protocol: "torrent".to_string(),
                extra,
            });
        }

        Ok(out)
    }

    fn build_request_body(&self, rss_key: Option<&str>, query: &SearchQuery) -> Value {
        let mut body = serde_json::Map::new();
        body.insert("action".to_string(), Value::String("search".to_string()));
        if let Some(rss) = rss_key {
            body.insert("rsskey".to_string(), Value::String(rss.to_string()));
        }
        if let Some(text) = query
            .text
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            body.insert("search".to_string(), Value::String(text.to_string()));
        }
        if let Some(imdb) = query.imdb_id.as_deref().and_then(normalize_imdb) {
            body.insert("imdb_id".to_string(), Value::String(imdb));
        }
        if let Some(tmdb) = query.tmdb_id.filter(|&id| id > 0) {
            body.insert("tmdb_id".to_string(), serde_json::json!(tmdb));
        }
        let raw_cats = if !query.categories.is_empty() {
            &query.categories
        } else {
            &self.cfg.categories
        };
        if let Some(c) = bhd_categories_param(query.kind, raw_cats) {
            body.insert("categories".to_string(), Value::String(c));
        }
        Value::Object(body)
    }
}

#[async_trait]
impl IndexerClient for BeyondHdAdapter {
    fn id(&self) -> &str {
        &self.cfg.id
    }

    fn name(&self) -> &str {
        &self.cfg.name
    }

    fn kind_label(&self) -> &'static str {
        "beyond_hd"
    }

    async fn search(&self, query: &SearchQuery) -> Result<Vec<ReleaseCandidate>> {
        let (api_key, rss_key) = self.credentials()?;
        let base_url =
            crate::validate_indexer_url_for_kind(self.base_url(), &self.cfg.id, self.cfg.kind)?;
        let base = base_url.as_str().trim_end_matches('/');
        let url = format!("{base}/api/torrents/{api_key}");
        let payload = self.build_request_body(rss_key, query);

        let mut secrets = vec![api_key];
        if let Some(r) = rss_key {
            secrets.push(r);
        }

        let resp = crate::gate::send_req_gated(
            self.http.post(&url).json(&payload),
            self.cfg.proxy_url.as_deref(),
        )
        .await
        .map_err(|e| match e {
            crate::gate::GateSendError::Rejected(_) => e.into_monarr_error(&self.cfg.id),
            crate::gate::GateSendError::Transport(msg) => MonarrError::Indexer {
                indexer: self.cfg.id.clone(),
                message: scrub_secrets(&format!("BeyondHD request failed: {msg}"), &secrets),
            },
        })?;

        if !resp.status().is_success() {
            return Err(crate::http_status_error(
                &self.cfg.id,
                resp.status(),
                resp.headers(),
                "BeyondHD search failed with ",
            ));
        }

        let json: Value =
            monarr_kernel::http::read_bounded_json(resp, crate::MAX_INDEXER_RESPONSE_BYTES)
                .await
                .map_err(|e| MonarrError::Indexer {
                    indexer: self.cfg.id.clone(),
                    message: scrub_secrets(&format!("BeyondHD JSON parse failed: {e}"), &secrets),
                })?;

        Self::parse_bhd_json(&self.cfg.id, &self.cfg.name, &json, &secrets)
    }

    async fn test_connection(&self) -> Result<String> {
        let (api_key, rss_key) = self.credentials()?;
        let validated =
            crate::validate_indexer_url_for_kind(self.base_url(), &self.cfg.id, self.cfg.kind)?;
        let url = format!(
            "{}/api/torrents/{}",
            validated.as_str().trim_end_matches('/'),
            api_key
        );
        let mut payload = serde_json::Map::new();
        payload.insert("action".to_string(), Value::String("search".to_string()));
        if let Some(r) = rss_key {
            payload.insert("rsskey".to_string(), Value::String(r.to_string()));
        }
        let mut secrets = vec![api_key];
        if let Some(r) = rss_key {
            secrets.push(r);
        }
        let resp = crate::gate::send_req_gated(
            self.http.post(&url).json(&Value::Object(payload)),
            self.cfg.proxy_url.as_deref(),
        )
        .await
        .map_err(|e| match e {
            crate::gate::GateSendError::Rejected(_) => e.into_monarr_error(&self.cfg.id),
            crate::gate::GateSendError::Transport(msg) => MonarrError::Indexer {
                indexer: self.cfg.id.clone(),
                message: scrub_secrets(&format!("BeyondHD verification failed: {msg}"), &secrets),
            },
        })?;
        if !resp.status().is_success() {
            return Err(crate::http_status_error(
                &self.cfg.id,
                resp.status(),
                resp.headers(),
                "BeyondHD verification failed with ",
            ));
        }
        let json: Value =
            monarr_kernel::http::read_bounded_json(resp, crate::MAX_INDEXER_RESPONSE_BYTES)
                .await
                .map_err(|e| MonarrError::Indexer {
                    indexer: self.cfg.id.clone(),
                    message: scrub_secrets(&format!("BeyondHD JSON parse failed: {e}"), &secrets),
                })?;
        let status_code = json
            .get("status_code")
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        if status_code != 1 {
            let msg = json
                .get("status_message")
                .or_else(|| json.get("message"))
                .and_then(|v| v.as_str())
                .unwrap_or("authentication or API error");
            return Err(MonarrError::Indexer {
                indexer: self.cfg.id.clone(),
                message: scrub_secrets(
                    &format!("BeyondHD verification failed (status_code {status_code}): {msg}"),
                    &secrets,
                ),
            });
        }
        let count = json
            .get("results")
            .and_then(|v| v.as_array())
            .map_or(0, Vec::len);
        Ok(format!("BeyondHD OK ({count} sample results)"))
    }

    async fn resolve_torrent_download(&self, torrent_id: &str) -> Result<ResolvedDownloadSpec> {
        let tid = torrent_id
            .trim()
            .parse::<u64>()
            .ok()
            .filter(|&id| id > 0)
            .ok_or_else(|| MonarrError::Indexer {
                indexer: self.cfg.id.clone(),
                message: format!("invalid BeyondHD torrent_id '{torrent_id}'"),
            })?;
        let (_, rss_key) = self.credentials()?;
        let rss = rss_key.ok_or_else(|| {
            MonarrError::Config(format!(
                "BeyondHD indexer '{}' requires rss_key/passkey for direct download resolution",
                self.cfg.id
            ))
        })?;
        let base = self.base_url();
        Ok(ResolvedDownloadSpec {
            url: SecretString::new(format!("{base}/torrent/download/{tid}.{rss}")),
            headers: Vec::new(),
            no_proxy: true,
        })
    }
}

fn parse_val_u64(v: &Value) -> Option<u64> {
    match v {
        Value::Number(n) => n.as_u64(),
        Value::String(s) => s.trim().parse::<u64>().ok(),
        _ => None,
    }
}

fn parse_val_string(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        }
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn parse_bool_lenient(v: Option<&Value>) -> bool {
    match v {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_u64() == Some(1),
        Some(Value::String(s)) => {
            let t = s.trim();
            t == "1" || t.eq_ignore_ascii_case("true") || t == "100%"
        }
        _ => false,
    }
}

fn normalize_imdb(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let digits = trimmed.strip_prefix("tt").unwrap_or(trimmed);
    if digits.is_empty()
        || !digits.chars().all(|c| c.is_ascii_digit())
        || digits.chars().all(|c| c == '0')
    {
        return None;
    }
    Some(format!("tt{digits}"))
}

fn parse_bhd_time(raw: &str) -> Option<DateTime<Utc>> {
    let trimmed = raw.trim();
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        return Some(dt.with_timezone(&Utc));
    }
    NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%d %H:%M:%S")
        .ok()
        .map(|dt| DateTime::<Utc>::from_naive_utc_and_offset(dt, Utc))
}

fn scrub_secrets(input: &str, secrets: &[&str]) -> String {
    let mut out = redact_embedded_urls(input);
    for secret in secrets {
        if !secret.is_empty() {
            out = out.replace(secret, "[REDACTED]");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{extract::Path, http::StatusCode, routing::post, Json, Router};
    use monarr_core::config::IndexerKind;
    use monarr_core::{MediaKind, SecretString};
    use tokio::net::TcpListener;

    fn test_http() -> Client {
        Client::builder().no_proxy().build().unwrap()
    }

    fn make_cfg(url: String) -> IndexerConfig {
        IndexerConfig {
            id: "bhd-native".into(),
            name: "BeyondHD".into(),
            kind: IndexerKind::BeyondHd,
            url,
            api_key: Some(SecretString::new("bhd_secret_api_key_abc")),
            passkey: Some(SecretString::new("bhd_secret_rss_key_xyz")),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn bhd_search_maps_flags_and_verifies_credentials_without_leaks() {
        let app = Router::new().route(
            "/api/torrents/{api_key}",
            post(|Path(api_key): Path<String>, Json(body): Json<Value>| async move {
                if api_key != "bhd_secret_api_key_abc" {
                    return (
                        StatusCode::OK,
                        Json(serde_json::json!({
                            "status_code": 0,
                            "status_message": format!("Invalid key {api_key}")
                        })),
                    );
                }
                assert_eq!(body.get("action").and_then(|v| v.as_str()), Some("search"));
                assert_eq!(
                    body.get("rsskey").and_then(|v| v.as_str()),
                    Some("bhd_secret_rss_key_xyz")
                );

                (
                    StatusCode::OK,
                    Json(serde_json::json!({
                        "status_code": 1,
                        "results": [
                            {
                                "id": 1001,
                                "name": "Dune.Part.Two.2024.2160p.BluRay.REMUX-FraMeSToR",
                                "info_hash": "0123456789ABCDEF0123456789ABCDEF01234567",
                                "size": 70000000000u64,
                                "seeders": 64,
                                "leechers": 3,
                                "download_url": "https://beyond-hd.me/torrent/download/1001.bhd_secret_rss_key_xyz",
                                "freeleech": 1,
                                "limited": 1,
                                "refund": 0,
                                "internal": 1,
                                "imdb_id": "tt15239678",
                                "tmdb_id": 693134,
                                "created_at": "2024-05-14 10:00:00"
                            }
                        ]
                    })),
                )
            }),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let base = format!("http://{addr}");
        let adapter = BeyondHdAdapter::new(make_cfg(base.clone()), test_http());
        assert_eq!(adapter.kind_label(), "beyond_hd");

        let results = adapter
            .search(&SearchQuery {
                kind: Some(MediaKind::Movie),
                imdb_id: Some("tt15239678".into()),
                tmdb_id: Some(693134),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(results.len(), 1);
        let r = &results[0];
        assert_eq!(r.title, "Dune.Part.Two.2024.2160p.BluRay.REMUX-FraMeSToR");
        assert!(r.is_freeleech);
        assert_eq!(r.download_volume_factor, 0.0);
        assert_eq!(r.extra.get("limited").map(String::as_str), Some("true"));
        assert_eq!(r.extra.get("internal").map(String::as_str), Some("true"));
        assert!(!r.extra.contains_key("refund"));
        assert_eq!(r.imdb_id.as_deref(), Some("tt15239678"));
        assert_eq!(r.tmdb_id, Some(693134));

        assert!(adapter
            .test_connection()
            .await
            .unwrap()
            .contains("BeyondHD OK"));

        let err = BeyondHdAdapter::verify_credentials(
            &test_http(),
            "wrong_bhd_key_secret",
            Some("wrong_rss_secret"),
            Some(&base),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(!err.contains("wrong_bhd_key_secret"));
        assert!(!err.contains("wrong_rss_secret"));
    }
}
