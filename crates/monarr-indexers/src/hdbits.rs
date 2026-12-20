use crate::categories::{hdbits_native_to_newznab, hdbits_newznab_to_native};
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

const HDBITS_DEFAULT_BASE_URL: &str = "https://hdbits.org";

pub struct HdbitsAdapter {
    cfg: IndexerConfig,
    http: Client,
}

impl HdbitsAdapter {
    pub fn new(cfg: IndexerConfig, http: Client) -> Self {
        Self { cfg, http }
    }

    fn base_url(&self) -> &str {
        let trimmed = self.cfg.url.trim().trim_end_matches('/');
        if trimmed.is_empty() {
            HDBITS_DEFAULT_BASE_URL
        } else {
            trimmed
        }
    }

    fn credentials(&self) -> Result<(&str, &str)> {
        let username = self
            .cfg
            .api_user
            .as_ref()
            .map(|s| s.expose_secret().trim())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                self.cfg
                    .extra_params
                    .get("username")
                    .map(String::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
            .ok_or_else(|| {
                MonarrError::Config(format!(
                    "HDBits indexer '{}' requires a non-empty username (api_user)",
                    self.cfg.id
                ))
            })?;
        let passkey = self
            .cfg
            .passkey
            .as_ref()
            .or(self.cfg.api_key.as_ref())
            .map(|s| s.expose_secret().trim())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                MonarrError::Config(format!(
                    "HDBits indexer '{}' requires a non-empty passkey",
                    self.cfg.id
                ))
            })?;
        Ok((username, passkey))
    }

    pub async fn verify_credentials(
        http: &Client,
        username: &str,
        passkey: &str,
        base_url: Option<&str>,
    ) -> Result<Value> {
        let user = username.trim();
        let key = passkey.trim();
        if user.is_empty() || key.is_empty() {
            return Err(MonarrError::Config(
                "HDBits requires both username and passkey".to_string(),
            ));
        }
        let base = base_url
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.trim_end_matches('/'))
            .unwrap_or(HDBITS_DEFAULT_BASE_URL);
        let validated = crate::validate_indexer_url_for_kind(
            base,
            "hdbits",
            monarr_core::config::IndexerKind::Hdbits,
        )?;
        let url = format!("{}/api/torrents", validated.as_str().trim_end_matches('/'));
        let payload = serde_json::json!({
            "username": user,
            "passkey": key,
            "limit": 1
        });

        let resp = crate::gate::send_req_gated(http.post(&url).json(&payload), None)
            .await
            .map_err(|e| match e {
                crate::gate::GateSendError::Rejected(_) => e.into_monarr_error("hdbits"),
                crate::gate::GateSendError::Transport(msg) => MonarrError::Indexer {
                    indexer: "hdbits".to_string(),
                    message: scrub_secrets(
                        &format!("HDBits verification request failed: {msg}"),
                        &[user, key],
                    ),
                },
            })?;

        if !resp.status().is_success() {
            return Err(crate::http_status_error(
                "hdbits",
                resp.status(),
                resp.headers(),
                "HDBits verification failed with ",
            ));
        }

        let json: Value =
            monarr_kernel::http::read_bounded_json(resp, crate::MAX_INDEXER_RESPONSE_BYTES)
                .await
                .map_err(|e| MonarrError::Indexer {
                    indexer: "hdbits".to_string(),
                    message: scrub_secrets(
                        &format!("HDBits verification JSON parse failed: {e}"),
                        &[user, key],
                    ),
                })?;

        let status = json.get("status").and_then(|v| v.as_i64()).unwrap_or(-1);
        if status != 0 {
            let msg = json
                .get("message")
                .and_then(|v| v.as_str())
                .unwrap_or("authentication or API error");
            return Err(MonarrError::Indexer {
                indexer: "hdbits".to_string(),
                message: scrub_secrets(
                    &format!("HDBits verification failed (status {status}): {msg}"),
                    &[user, key],
                ),
            });
        }

        let sample_count = json
            .get("data")
            .and_then(|v| v.as_array())
            .map_or(0, Vec::len);

        Ok(serde_json::json!({
            "ok": true,
            "status": 0,
            "sample_count": sample_count,
        }))
    }

    pub fn parse_hdbits_json(
        indexer_id: &str,
        indexer_name: &str,
        base_url: &str,
        passkey: &str,
        val: &Value,
    ) -> Result<Vec<ReleaseCandidate>> {
        let status = val.get("status").and_then(|v| v.as_i64()).unwrap_or(-1);
        if status != 0 {
            let msg = val
                .get("message")
                .and_then(|v| v.as_str())
                .unwrap_or("HDBits API error");
            return Err(MonarrError::Indexer {
                indexer: indexer_id.to_string(),
                message: scrub_secrets(
                    &format!("HDBits error (status {status}): {msg}"),
                    &[passkey],
                ),
            });
        }

        let base = base_url.trim_end_matches('/');
        let mut out = Vec::new();
        let Some(items) = val.get("data").and_then(|v| v.as_array()) else {
            return Ok(out);
        };

        for item in items {
            let Some(tid) = item.get("id").and_then(parse_val_u64).filter(|&id| id > 0) else {
                continue;
            };
            let title = item
                .get("name")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .unwrap_or_default()
                .to_string();
            if title.is_empty() {
                continue;
            }
            let download_url = format!("{base}/download.php?id={tid}&passkey={passkey}");
            let info_hash = item
                .get("hash")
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
            let is_freeleech = match item.get("freeleech") {
                Some(Value::String(s)) => s.trim().eq_ignore_ascii_case("yes") || s.trim() == "1",
                Some(Value::Bool(b)) => *b,
                Some(Value::Number(n)) => n.as_u64() == Some(1),
                _ => false,
            };

            let mut extra = BTreeMap::new();
            if item.get("type_origin").and_then(parse_val_u64) == Some(1) {
                extra.insert("internal".to_string(), "true".to_string());
                extra.insert("type_origin".to_string(), "1".to_string());
            }

            let imdb_id = item
                .pointer("/imdb/id")
                .and_then(parse_val_u64)
                .filter(|&id| id > 0)
                .map(|id| format!("tt{id:07}"));
            let tvdb_id = item
                .pointer("/tvdb/id")
                .and_then(parse_val_u64)
                .filter(|&id| id > 0);
            let published_at = item
                .get("added")
                .and_then(|v| v.as_str())
                .and_then(parse_hdbits_time);

            let type_category = item.get("type_category").and_then(parse_val_u64);
            let type_medium = item.get("type_medium").and_then(parse_val_u64);
            let categories = hdbits_native_to_newznab(type_category, type_medium, &title);

            out.push(ReleaseCandidate {
                id: tid.to_string(),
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
                tmdb_id: None,
                tvdb_id,
                protocol: "torrent".to_string(),
                extra,
            });
        }

        Ok(out)
    }

    fn build_request_body(&self, username: &str, passkey: &str, query: &SearchQuery) -> Value {
        let mut body = serde_json::Map::new();
        body.insert("username".to_string(), Value::String(username.to_string()));
        body.insert("passkey".to_string(), Value::String(passkey.to_string()));

        if let Some(text) = query
            .text
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            body.insert("search".to_string(), Value::String(text.to_string()));
        }

        if let Some(imdb_num) = query
            .imdb_id
            .as_deref()
            .and_then(|s| s.trim().trim_start_matches("tt").parse::<u64>().ok())
            .filter(|&id| id > 0)
        {
            body.insert("imdb".to_string(), serde_json::json!({ "id": imdb_num }));
        }

        if let Some(tvdb_id) = query.tvdb_id.filter(|&id| id > 0) {
            let mut tvdb_obj = serde_json::Map::new();
            tvdb_obj.insert("id".to_string(), serde_json::json!(tvdb_id));
            if let Some(season) = query.season {
                tvdb_obj.insert("season".to_string(), serde_json::json!(season));
            }
            if let Some(episode) = query.episode {
                tvdb_obj.insert("episode".to_string(), serde_json::json!(episode));
            }
            body.insert("tvdb".to_string(), Value::Object(tvdb_obj));
        }

        let raw_cats = if !query.categories.is_empty() {
            &query.categories
        } else {
            &self.cfg.categories
        };
        let cats = hdbits_newznab_to_native(raw_cats);
        if !cats.is_empty() {
            body.insert("category".to_string(), serde_json::json!(cats));
        }

        if let Some(limit) = query.limit {
            body.insert("limit".to_string(), serde_json::json!(limit));
        }

        Value::Object(body)
    }
}

#[async_trait]
impl IndexerClient for HdbitsAdapter {
    fn id(&self) -> &str {
        &self.cfg.id
    }

    fn name(&self) -> &str {
        &self.cfg.name
    }

    fn kind_label(&self) -> &'static str {
        "hdbits"
    }

    async fn search(&self, query: &SearchQuery) -> Result<Vec<ReleaseCandidate>> {
        let (username, passkey) = self.credentials()?;
        let base_url =
            crate::validate_indexer_url_for_kind(self.base_url(), &self.cfg.id, self.cfg.kind)?;
        let base = base_url.as_str().trim_end_matches('/');
        let url = format!("{base}/api/torrents");
        let payload = self.build_request_body(username, passkey, query);

        let resp = crate::gate::send_req_gated(
            self.http.post(&url).json(&payload),
            self.cfg.proxy_url.as_deref(),
        )
        .await
        .map_err(|e| match e {
            crate::gate::GateSendError::Rejected(_) => e.into_monarr_error(&self.cfg.id),
            crate::gate::GateSendError::Transport(msg) => MonarrError::Indexer {
                indexer: self.cfg.id.clone(),
                message: scrub_secrets(
                    &format!(
                        "HDBits request failed ({}): {msg}",
                        redact_embedded_urls(&url)
                    ),
                    &[username, passkey],
                ),
            },
        })?;

        if !resp.status().is_success() {
            return Err(crate::http_status_error(
                &self.cfg.id,
                resp.status(),
                resp.headers(),
                "HDBits search failed with ",
            ));
        }

        let json: Value =
            monarr_kernel::http::read_bounded_json(resp, crate::MAX_INDEXER_RESPONSE_BYTES)
                .await
                .map_err(|e| MonarrError::Indexer {
                    indexer: self.cfg.id.clone(),
                    message: scrub_secrets(
                        &format!("HDBits JSON parse failed: {e}"),
                        &[username, passkey],
                    ),
                })?;

        Self::parse_hdbits_json(&self.cfg.id, &self.cfg.name, base, passkey, &json)
    }

    async fn test_connection(&self) -> Result<String> {
        let (username, passkey) = self.credentials()?;
        let validated =
            crate::validate_indexer_url_for_kind(self.base_url(), &self.cfg.id, self.cfg.kind)?;
        let url = format!("{}/api/torrents", validated.as_str().trim_end_matches('/'));
        let payload = serde_json::json!({
            "username": username,
            "passkey": passkey,
            "limit": 1
        });
        let resp = crate::gate::send_req_gated(
            self.http.post(&url).json(&payload),
            self.cfg.proxy_url.as_deref(),
        )
        .await
        .map_err(|e| match e {
            crate::gate::GateSendError::Rejected(_) => e.into_monarr_error(&self.cfg.id),
            crate::gate::GateSendError::Transport(msg) => MonarrError::Indexer {
                indexer: self.cfg.id.clone(),
                message: scrub_secrets(
                    &format!("HDBits verification request failed: {msg}"),
                    &[username, passkey],
                ),
            },
        })?;
        if !resp.status().is_success() {
            return Err(crate::http_status_error(
                &self.cfg.id,
                resp.status(),
                resp.headers(),
                "HDBits verification failed with ",
            ));
        }
        let json: Value =
            monarr_kernel::http::read_bounded_json(resp, crate::MAX_INDEXER_RESPONSE_BYTES)
                .await
                .map_err(|e| MonarrError::Indexer {
                    indexer: self.cfg.id.clone(),
                    message: scrub_secrets(
                        &format!("HDBits verification JSON parse failed: {e}"),
                        &[username, passkey],
                    ),
                })?;
        let status = json.get("status").and_then(|v| v.as_i64()).unwrap_or(-1);
        if status != 0 {
            let msg = json
                .get("message")
                .and_then(|v| v.as_str())
                .unwrap_or("authentication or API error");
            return Err(MonarrError::Indexer {
                indexer: self.cfg.id.clone(),
                message: scrub_secrets(
                    &format!("HDBits verification failed (status {status}): {msg}"),
                    &[username, passkey],
                ),
            });
        }
        let count = json
            .get("data")
            .and_then(|v| v.as_array())
            .map_or(0, Vec::len);
        Ok(format!("HDBits OK ({count} sample torrents)"))
    }

    async fn resolve_torrent_download(&self, torrent_id: &str) -> Result<ResolvedDownloadSpec> {
        let tid = torrent_id
            .trim()
            .parse::<u64>()
            .ok()
            .filter(|&id| id > 0)
            .ok_or_else(|| MonarrError::Indexer {
                indexer: self.cfg.id.clone(),
                message: format!("invalid HDBits torrent_id '{torrent_id}'"),
            })?;
        let (_, passkey) = self.credentials()?;
        let base = self.base_url();
        Ok(ResolvedDownloadSpec {
            url: SecretString::new(format!("{base}/download.php?id={tid}&passkey={passkey}")),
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

fn parse_hdbits_time(raw: &str) -> Option<DateTime<Utc>> {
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
    use axum::{http::StatusCode, routing::post, Json, Router};
    use monarr_core::config::IndexerKind;
    use monarr_core::SecretString;
    use tokio::net::TcpListener;

    fn test_http() -> Client {
        Client::builder().no_proxy().build().unwrap()
    }

    fn make_cfg(url: String) -> IndexerConfig {
        IndexerConfig {
            id: "hdbits-native".into(),
            name: "HDBits".into(),
            kind: IndexerKind::Hdbits,
            url,
            api_user: Some(SecretString::new("hdb_secret_user")),
            passkey: Some(SecretString::new("hdb_secret_passkey_012345")),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn hdbits_search_maps_results_and_redacts_secrets() {
        let app = Router::new().route(
            "/api/torrents",
            post(|Json(body): Json<Value>| async move {
                if body.get("username").and_then(|v| v.as_str()) != Some("hdb_secret_user")
                    || body.get("passkey").and_then(|v| v.as_str())
                        != Some("hdb_secret_passkey_012345")
                {
                    return (
                        StatusCode::OK,
                        Json(serde_json::json!({
                            "status": 5,
                            "message": "Invalid passkey for hdb_secret_user"
                        })),
                    );
                }

                if body.get("limit").and_then(|v| v.as_u64()) == Some(1)
                    && body.get("imdb").is_none()
                {
                    return (
                        StatusCode::OK,
                        Json(serde_json::json!({
                            "status": 0,
                            "data": [{ "id": 1, "name": "Ping" }]
                        })),
                    );
                }

                assert_eq!(
                    body.pointer("/imdb/id").and_then(|v| v.as_u64()),
                    Some(15239678)
                );
                assert_eq!(
                    body.pointer("/tvdb/id").and_then(|v| v.as_u64()),
                    Some(371980)
                );
                assert_eq!(
                    body.pointer("/tvdb/season").and_then(|v| v.as_u64()),
                    Some(1)
                );
                assert_eq!(
                    body.pointer("/tvdb/episode").and_then(|v| v.as_u64()),
                    Some(2)
                );

                (
                    StatusCode::OK,
                    Json(serde_json::json!({
                        "status": 0,
                        "data": [
                            {
                                "id": 5511,
                                "hash": "AABBCCDDEEFF00112233445566778899AABBCCDD",
                                "name": "Severance.S01E02.1080p.WEB-DL-CtrlHD",
                                "size": 4294967296u64,
                                "seeders": 35,
                                "leechers": 2,
                                "freeleech": "yes",
                                "type_origin": 1,
                                "added": "2025-01-10T08:00:00Z",
                                "imdb": { "id": 15239678 },
                                "tvdb": { "id": 371980 }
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
        let adapter = HdbitsAdapter::new(make_cfg(base.clone()), test_http());
        assert_eq!(adapter.kind_label(), "hdbits");

        let results = adapter
            .search(&SearchQuery {
                imdb_id: Some("tt15239678".into()),
                tvdb_id: Some(371980),
                season: Some(1),
                episode: Some(2),
                ..Default::default()
            })
            .await
            .unwrap();

        assert_eq!(results.len(), 1);
        let r = &results[0];
        assert_eq!(r.title, "Severance.S01E02.1080p.WEB-DL-CtrlHD");
        assert_eq!(
            r.download_url,
            format!("{base}/download.php?id=5511&passkey=hdb_secret_passkey_012345")
        );
        assert_eq!(
            r.info_hash.as_deref(),
            Some("aabbccddeeff00112233445566778899aabbccdd")
        );
        assert!(r.is_freeleech);
        assert_eq!(r.download_volume_factor, 0.0);
        assert_eq!(r.extra.get("internal").map(String::as_str), Some("true"));
        assert_eq!(r.imdb_id.as_deref(), Some("tt15239678"));
        assert_eq!(r.tvdb_id, Some(371980));

        assert!(adapter
            .test_connection()
            .await
            .unwrap()
            .contains("HDBits OK"));

        let err = HdbitsAdapter::verify_credentials(
            &test_http(),
            "bad_user_secret",
            "bad_pass_secret",
            Some(&base),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(!err.contains("bad_user_secret"));
        assert!(!err.contains("bad_pass_secret"));
    }
}
