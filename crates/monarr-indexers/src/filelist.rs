use crate::categories::{filelist_native_to_newznab, filelist_newznab_to_native};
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

const FILELIST_DEFAULT_BASE_URL: &str = "https://filelist.io";

pub struct FileListAdapter {
    cfg: IndexerConfig,
    http: Client,
}

impl FileListAdapter {
    pub fn new(cfg: IndexerConfig, http: Client) -> Self {
        Self { cfg, http }
    }

    fn base_url(&self) -> &str {
        let trimmed = self.cfg.url.trim().trim_end_matches('/');
        if trimmed.is_empty() {
            FILELIST_DEFAULT_BASE_URL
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
                    "FileList indexer '{}' requires a non-empty username (api_user)",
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
                    "FileList indexer '{}' requires a non-empty passkey",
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
                "FileList requires both username and passkey".to_string(),
            ));
        }
        let base = base_url
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.trim_end_matches('/'))
            .unwrap_or(FILELIST_DEFAULT_BASE_URL);

        let validated = crate::validate_indexer_url_for_kind(
            base,
            "filelist",
            monarr_core::config::IndexerKind::FileList,
        )?;
        let mut parsed = url::Url::parse(&format!(
            "{}/api.php",
            validated.as_str().trim_end_matches('/')
        ))
        .map_err(|e| MonarrError::Indexer {
            indexer: "filelist".to_string(),
            message: format!("invalid FileList url: {e}"),
        })?;
        {
            let mut qp = parsed.query_pairs_mut();
            qp.append_pair("username", user);
            qp.append_pair("passkey", key);
            qp.append_pair("action", "latest-torrents");
        }

        let resp = crate::gate::send_req_gated(http.get(parsed.as_str()), None)
            .await
            .map_err(|e| match e {
                crate::gate::GateSendError::Rejected(_) => e.into_monarr_error("filelist"),
                crate::gate::GateSendError::Transport(msg) => MonarrError::Indexer {
                    indexer: "filelist".to_string(),
                    message: scrub_secrets(
                        &format!("FileList verification request failed: {msg}"),
                        &[user, key],
                    ),
                },
            })?;

        if !resp.status().is_success() {
            return Err(crate::http_status_error(
                "filelist",
                resp.status(),
                resp.headers(),
                "FileList verification failed with ",
            ));
        }

        let json: Value =
            monarr_kernel::http::read_bounded_json(resp, crate::MAX_INDEXER_RESPONSE_BYTES)
                .await
                .map_err(|e| MonarrError::Indexer {
                    indexer: "filelist".to_string(),
                    message: scrub_secrets(
                        &format!("FileList verification JSON parse failed: {e}"),
                        &[user, key],
                    ),
                })?;

        if let Some(err_msg) = json.get("error").and_then(|v| v.as_str()) {
            return Err(MonarrError::Indexer {
                indexer: "filelist".to_string(),
                message: scrub_secrets(&format!("FileList error: {err_msg}"), &[user, key]),
            });
        }

        let Some(arr) = json.as_array() else {
            return Err(MonarrError::Indexer {
                indexer: "filelist".to_string(),
                message: "FileList verification failed: expected JSON array".to_string(),
            });
        };

        Ok(serde_json::json!({
            "ok": true,
            "sample_count": arr.len(),
        }))
    }

    pub fn parse_filelist_json(
        indexer_id: &str,
        indexer_name: &str,
        val: &Value,
        secrets: &[&str],
    ) -> Result<Vec<ReleaseCandidate>> {
        if let Some(err_msg) = val.get("error").and_then(|v| v.as_str()) {
            return Err(MonarrError::Indexer {
                indexer: indexer_id.to_string(),
                message: scrub_secrets(&format!("FileList error: {err_msg}"), secrets),
            });
        }

        let Some(items) = val.as_array() else {
            return Ok(Vec::new());
        };

        let mut out = Vec::with_capacity(items.len());
        for item in items {
            let title = item
                .get("name")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .unwrap_or_default()
                .to_string();
            let download_url = item
                .get("download_link")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .unwrap_or_default()
                .to_string();
            if title.is_empty() || download_url.is_empty() {
                continue;
            }

            let size_bytes = item.get("size").and_then(parse_val_u64).unwrap_or(0);
            let seeders = item
                .get("seeders")
                .and_then(parse_val_u64)
                .and_then(|n| u32::try_from(n).ok());
            let leechers = item
                .get("leechers")
                .and_then(parse_val_u64)
                .and_then(|n| u32::try_from(n).ok());
            let is_freeleech = parse_bool_one(item.get("freeleech"));
            let is_doubleup = parse_bool_one(item.get("doubleup"));
            let is_internal = parse_bool_one(item.get("internal"));

            let mut extra = BTreeMap::new();
            if is_doubleup {
                extra.insert("doubleup".to_string(), "true".to_string());
            }
            if is_internal {
                extra.insert("internal".to_string(), "true".to_string());
            }

            let imdb_id = item
                .get("imdb")
                .and_then(parse_val_string)
                .and_then(|s| normalize_imdb(&s));
            let published_at = item
                .get("upload_date")
                .and_then(|v| v.as_str())
                .and_then(parse_fl_time);
            let id = item
                .get("id")
                .and_then(parse_val_string)
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());

            let categories = item
                .get("category")
                .and_then(parse_val_string)
                .map(|c| filelist_native_to_newznab(&c))
                .unwrap_or_default();

            out.push(ReleaseCandidate {
                id,
                indexer_id: indexer_id.to_string(),
                indexer_name: indexer_name.to_string(),
                title,
                download_url,
                info_hash: None,
                size_bytes,
                seeders,
                leechers,
                is_freeleech,
                download_volume_factor: if is_freeleech { 0.0 } else { 1.0 },
                upload_volume_factor: if is_doubleup { 2.0 } else { 1.0 },
                published_at,
                categories,
                imdb_id,
                tmdb_id: None,
                tvdb_id: None,
                protocol: "torrent".to_string(),
                extra,
            });
        }

        Ok(out)
    }

    fn build_search_url(
        &self,
        username: &str,
        passkey: &str,
        query: &SearchQuery,
    ) -> Result<String> {
        let base_url =
            crate::validate_indexer_url_for_kind(self.base_url(), &self.cfg.id, self.cfg.kind)?;
        let base = base_url.as_str().trim_end_matches('/');
        let mut parsed =
            url::Url::parse(&format!("{base}/api.php")).map_err(|e| MonarrError::Indexer {
                indexer: self.cfg.id.clone(),
                message: format!("invalid FileList url: {e}"),
            })?;
        {
            let mut qp = parsed.query_pairs_mut();
            qp.append_pair("username", username);
            qp.append_pair("passkey", passkey);

            if let Some(imdb) = query.imdb_id.as_deref().and_then(normalize_imdb) {
                qp.append_pair("action", "search-torrents");
                qp.append_pair("type", "imdb");
                qp.append_pair("query", &imdb);
            } else if let Some(text) = query
                .text
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                qp.append_pair("action", "search-torrents");
                qp.append_pair("type", "name");
                qp.append_pair("query", text);
            } else {
                qp.append_pair("action", "latest-torrents");
            }

            let raw_cats = if !query.categories.is_empty() {
                &query.categories
            } else {
                &self.cfg.categories
            };
            let cats = filelist_newznab_to_native(raw_cats);
            if !cats.is_empty() {
                let joined = cats
                    .iter()
                    .map(|c| c.to_string())
                    .collect::<Vec<_>>()
                    .join(",");
                qp.append_pair("category", &joined);
            }
        }
        Ok(parsed.to_string())
    }
}

#[async_trait]
impl IndexerClient for FileListAdapter {
    fn id(&self) -> &str {
        &self.cfg.id
    }

    fn name(&self) -> &str {
        &self.cfg.name
    }

    fn kind_label(&self) -> &'static str {
        "filelist"
    }

    async fn search(&self, query: &SearchQuery) -> Result<Vec<ReleaseCandidate>> {
        let (username, passkey) = self.credentials()?;
        let url = self.build_search_url(username, passkey, query)?;
        let secrets = [username, passkey];

        let resp = crate::gate::send_req_gated(self.http.get(&url), self.cfg.proxy_url.as_deref())
            .await
            .map_err(|e| match e {
                crate::gate::GateSendError::Rejected(_) => e.into_monarr_error(&self.cfg.id),
                crate::gate::GateSendError::Transport(msg) => MonarrError::Indexer {
                    indexer: self.cfg.id.clone(),
                    message: scrub_secrets(&format!("FileList request failed: {msg}"), &secrets),
                },
            })?;

        if !resp.status().is_success() {
            return Err(crate::http_status_error(
                &self.cfg.id,
                resp.status(),
                resp.headers(),
                "FileList search failed with ",
            ));
        }

        let json: Value =
            monarr_kernel::http::read_bounded_json(resp, crate::MAX_INDEXER_RESPONSE_BYTES)
                .await
                .map_err(|e| MonarrError::Indexer {
                    indexer: self.cfg.id.clone(),
                    message: scrub_secrets(&format!("FileList JSON parse failed: {e}"), &secrets),
                })?;

        Self::parse_filelist_json(&self.cfg.id, &self.cfg.name, &json, &secrets)
    }

    async fn test_connection(&self) -> Result<String> {
        let (username, passkey) = self.credentials()?;
        let validated =
            crate::validate_indexer_url_for_kind(self.base_url(), &self.cfg.id, self.cfg.kind)?;
        let mut parsed = url::Url::parse(&format!(
            "{}/api.php",
            validated.as_str().trim_end_matches('/')
        ))
        .map_err(|e| MonarrError::Indexer {
            indexer: self.cfg.id.clone(),
            message: format!("invalid FileList url: {e}"),
        })?;
        {
            let mut qp = parsed.query_pairs_mut();
            qp.append_pair("username", username);
            qp.append_pair("passkey", passkey);
            qp.append_pair("action", "latest-torrents");
        }
        let resp = crate::gate::send_req_gated(
            self.http.get(parsed.as_str()),
            self.cfg.proxy_url.as_deref(),
        )
        .await
        .map_err(|e| match e {
            crate::gate::GateSendError::Rejected(_) => e.into_monarr_error(&self.cfg.id),
            crate::gate::GateSendError::Transport(msg) => MonarrError::Indexer {
                indexer: self.cfg.id.clone(),
                message: scrub_secrets(
                    &format!("FileList verification request failed: {msg}"),
                    &[username, passkey],
                ),
            },
        })?;
        if !resp.status().is_success() {
            return Err(crate::http_status_error(
                &self.cfg.id,
                resp.status(),
                resp.headers(),
                "FileList verification failed with ",
            ));
        }
        let json: Value =
            monarr_kernel::http::read_bounded_json(resp, crate::MAX_INDEXER_RESPONSE_BYTES)
                .await
                .map_err(|e| MonarrError::Indexer {
                    indexer: self.cfg.id.clone(),
                    message: scrub_secrets(
                        &format!("FileList verification JSON parse failed: {e}"),
                        &[username, passkey],
                    ),
                })?;
        if let Some(err_msg) = json.get("error").and_then(|v| v.as_str()) {
            return Err(MonarrError::Indexer {
                indexer: self.cfg.id.clone(),
                message: scrub_secrets(&format!("FileList error: {err_msg}"), &[username, passkey]),
            });
        }
        let count = json.as_array().map_or(0, Vec::len);
        Ok(format!("FileList OK ({count} latest torrents)"))
    }

    async fn resolve_torrent_download(&self, torrent_id: &str) -> Result<ResolvedDownloadSpec> {
        let tid = torrent_id
            .trim()
            .parse::<u64>()
            .ok()
            .filter(|&id| id > 0)
            .ok_or_else(|| MonarrError::Indexer {
                indexer: self.cfg.id.clone(),
                message: format!("invalid FileList torrent_id '{torrent_id}'"),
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

fn parse_bool_one(v: Option<&Value>) -> bool {
    match v {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_u64() == Some(1),
        Some(Value::String(s)) => {
            let t = s.trim();
            t == "1" || t.eq_ignore_ascii_case("true")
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

fn parse_fl_time(raw: &str) -> Option<DateTime<Utc>> {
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
    use axum::{extract::Query, http::StatusCode, routing::get, Json, Router};
    use monarr_core::config::IndexerKind;
    use monarr_core::SecretString;
    use std::collections::HashMap;
    use tokio::net::TcpListener;

    fn test_http() -> Client {
        Client::builder().no_proxy().build().unwrap()
    }

    fn make_cfg(url: String) -> IndexerConfig {
        IndexerConfig {
            id: "filelist-native".into(),
            name: "FileList".into(),
            kind: IndexerKind::FileList,
            url,
            api_user: Some(SecretString::new("fl_secret_user")),
            passkey: Some(SecretString::new("fl_secret_passkey_789")),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn filelist_search_imdb_name_and_latest_and_error_redaction() {
        let app = Router::new().route(
            "/api.php",
            get(|Query(params): Query<HashMap<String, String>>| async move {
                if params.get("username").map(String::as_str) != Some("fl_secret_user")
                    || params.get("passkey").map(String::as_str) != Some("fl_secret_passkey_789")
                {
                    return (
                        StatusCode::OK,
                        Json(serde_json::json!({
                            "error": format!(
                                "Invalid passkey {} for {}",
                                params.get("passkey").cloned().unwrap_or_default(),
                                params.get("username").cloned().unwrap_or_default()
                            )
                        })),
                    );
                }

                let action = params.get("action").map(String::as_str).unwrap_or("");
                if action == "search-torrents" {
                    assert_eq!(params.get("type").map(String::as_str), Some("imdb"));
                    assert_eq!(params.get("query").map(String::as_str), Some("tt15239678"));
                } else {
                    assert_eq!(action, "latest-torrents");
                }

                (
                    StatusCode::OK,
                    Json(serde_json::json!([
                        {
                            "id": 7788,
                            "name": "Dune.Part.Two.2024.1080p.BluRay.x264-RO",
                            "download_link": "https://filelist.io/download.php?id=7788&passkey=fl_secret_passkey_789",
                            "size": 15000000000u64,
                            "seeders": 120,
                            "leechers": 5,
                            "freeleech": 1,
                            "doubleup": 1,
                            "internal": 1,
                            "imdb": "tt15239678",
                            "upload_date": "2024-05-14 16:45:00"
                        }
                    ])),
                )
            }),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let base = format!("http://{addr}");
        let adapter = FileListAdapter::new(make_cfg(base.clone()), test_http());
        assert_eq!(adapter.kind_label(), "filelist");

        let results = adapter
            .search(&SearchQuery {
                imdb_id: Some("tt15239678".into()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(results.len(), 1);
        let r = &results[0];
        assert_eq!(r.title, "Dune.Part.Two.2024.1080p.BluRay.x264-RO");
        assert!(r.is_freeleech);
        assert_eq!(r.download_volume_factor, 0.0);
        assert_eq!(r.upload_volume_factor, 2.0);
        assert_eq!(r.extra.get("doubleup").map(String::as_str), Some("true"));
        assert_eq!(r.extra.get("internal").map(String::as_str), Some("true"));
        assert_eq!(r.imdb_id.as_deref(), Some("tt15239678"));

        // Empty query triggers latest-torrents.
        let latest = adapter.search(&SearchQuery::default()).await.unwrap();
        assert_eq!(latest.len(), 1);

        assert!(adapter
            .test_connection()
            .await
            .unwrap()
            .contains("FileList OK"));

        let err = FileListAdapter::verify_credentials(
            &test_http(),
            "bad_fl_user_secret",
            "bad_fl_pass_secret",
            Some(&base),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(!err.contains("bad_fl_user_secret"));
        assert!(!err.contains("bad_fl_pass_secret"));
    }
}
