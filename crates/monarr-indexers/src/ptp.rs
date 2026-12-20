use async_trait::async_trait;
use chrono::{DateTime, NaiveDateTime, Utc};
use monarr_core::config::IndexerConfig;
use monarr_core::{
    candidate_extra, redact_embedded_urls, IndexerClient, MonarrError, ReleaseCandidate,
    ResolvedDownloadSpec, Result, SearchQuery, SecretString,
};
use reqwest::Client;
use serde_json::Value;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};
use tokio::sync::RwLock;

const PTP_DEFAULT_BASE_URL: &str = "https://passthepopcorn.me";
const PTP_AUTH_CACHE_TTL: Duration = Duration::from_secs(45 * 60);

pub struct PtpAdapter {
    cfg: IndexerConfig,
    http: Client,
    auth_cache: RwLock<Option<(SecretString, SecretString, Instant)>>,
}

impl PtpAdapter {
    pub fn new(cfg: IndexerConfig, http: Client) -> Self {
        Self {
            cfg,
            http,
            auth_cache: RwLock::new(None),
        }
    }

    async fn cache_auth_keys_from_json(&self, val: &Value) {
        let auth_key = val
            .get("AuthKey")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let pass_key = val
            .get("PassKey")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let (Some(ak), Some(pk)) = (auth_key, pass_key) {
            *self.auth_cache.write().await =
                Some((SecretString::new(ak), SecretString::new(pk), Instant::now()));
        }
    }

    async fn ensure_auth_keys(&self) -> Result<(SecretString, SecretString)> {
        if let Some((ak, pk, cached_at)) = self.auth_cache.read().await.clone() {
            if cached_at.elapsed() < PTP_AUTH_CACHE_TTL {
                return Ok((ak, pk));
            }
        }
        let (api_user, api_key) = self.credentials()?;
        let base_url =
            crate::validate_indexer_url_for_kind(self.base_url(), &self.cfg.id, self.cfg.kind)?;
        let base = base_url.as_str().trim_end_matches('/');
        let url = format!("{base}/torrents.php?action=advanced&json=noredirect&page=1");
        let resp = crate::gate::send_req_gated(
            self.http
                .get(&url)
                .header("ApiUser", api_user)
                .header("ApiKey", api_key),
            self.cfg.proxy_url.as_deref(),
        )
        .await
        .map_err(|e| match e {
            crate::gate::GateSendError::Rejected(_) => e.into_monarr_error(&self.cfg.id),
            crate::gate::GateSendError::Transport(msg) => MonarrError::Indexer {
                indexer: self.cfg.id.clone(),
                message: scrub_secrets(
                    &format!("PTP authkey refresh failed: {msg}"),
                    &[api_user, api_key],
                ),
            },
        })?;
        if !resp.status().is_success() {
            if matches!(
                resp.status(),
                reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN
            ) {
                *self.auth_cache.write().await = None;
            }
            if resp.status() == reqwest::StatusCode::TOO_MANY_REQUESTS {
                return Err(crate::http_status_error(
                    &self.cfg.id,
                    resp.status(),
                    resp.headers(),
                    "PTP authkey refresh failed with ",
                ));
            }
            return Err(MonarrError::Indexer {
                indexer: self.cfg.id.clone(),
                message: format!("PTP authkey refresh failed with HTTP {}", resp.status()),
            });
        }
        let json: Value =
            monarr_kernel::http::read_bounded_json(resp, crate::MAX_INDEXER_RESPONSE_BYTES)
                .await
                .map_err(|_e| MonarrError::Indexer {
                    indexer: self.cfg.id.clone(),
                    message: "PTP authkey refresh returned invalid JSON".to_string(),
                })?;
        self.cache_auth_keys_from_json(&json).await;
        self.auth_cache
            .read()
            .await
            .clone()
            .map(|(ak, pk, _)| (ak, pk))
            .ok_or_else(|| MonarrError::Indexer {
                indexer: self.cfg.id.clone(),
                message: "PTP response missing AuthKey/PassKey".to_string(),
            })
    }

    fn base_url(&self) -> &str {
        let trimmed = self.cfg.url.trim().trim_end_matches('/');
        if trimmed.is_empty() {
            PTP_DEFAULT_BASE_URL
        } else {
            trimmed
        }
    }

    fn credentials(&self) -> Result<(&str, &str)> {
        let api_user = self
            .cfg
            .api_user
            .as_ref()
            .map(|s| s.expose_secret().trim())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                MonarrError::Config(format!(
                    "PTP indexer '{}' requires a non-empty api_user",
                    self.cfg.id
                ))
            })?;
        let api_key = self
            .cfg
            .api_key
            .as_ref()
            .map(|s| s.expose_secret().trim())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                MonarrError::Config(format!(
                    "PTP indexer '{}' requires a non-empty api_key",
                    self.cfg.id
                ))
            })?;
        if api_user == api_key {
            return Err(MonarrError::Config(format!(
                "PTP indexer '{}' has identical ApiUser and ApiKey — update `ptp.api_user` and `ptp.api_key` in Vault with distinct credentials from PTP Edit Profile -> Security",
                self.cfg.id
            )));
        }
        Ok((api_user, api_key))
    }

    pub async fn verify_credentials(
        http: &Client,
        api_user: &str,
        api_key: &str,
        base_url: Option<&str>,
    ) -> Result<Value> {
        let user = api_user.trim();
        let key = api_key.trim();
        if user.is_empty() || key.is_empty() {
            return Err(MonarrError::Config(
                "PTP requires both ApiUser and ApiKey".to_string(),
            ));
        }
        if user == key {
            return Err(MonarrError::Config(
                "PTP ApiUser and ApiKey cannot be identical — copy the distinct ApiUser and ApiKey from PTP Edit Profile -> Security".to_string(),
            ));
        }
        let base = base_url
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.trim_end_matches('/'))
            .unwrap_or(PTP_DEFAULT_BASE_URL);
        let validated = crate::validate_indexer_url_for_kind(
            base,
            "ptp",
            monarr_core::config::IndexerKind::Ptp,
        )?;
        let url = format!(
            "{}/torrents.php?action=advanced&json=noredirect&page=1",
            validated.as_str().trim_end_matches('/')
        );

        let resp = crate::gate::send_req_gated(
            http.get(&url).header("ApiUser", user).header("ApiKey", key),
            None,
        )
        .await
        .map_err(|e| match e {
            crate::gate::GateSendError::Rejected(_) => e.into_monarr_error("ptp"),
            crate::gate::GateSendError::Transport(msg) => MonarrError::Indexer {
                indexer: "ptp".to_string(),
                message: scrub_secrets(
                    &format!("PTP verification request failed: {msg}"),
                    &[user, key],
                ),
            },
        })?;

        let status = resp.status();
        let headers = resp.headers().clone();
        let body = crate::read_bounded_text(resp, crate::MAX_INDEXER_RESPONSE_BYTES)
            .await
            .map_err(|e| MonarrError::Indexer {
                indexer: "ptp".to_string(),
                message: scrub_secrets(
                    &format!("PTP verification body read failed: {e}"),
                    &[user, key],
                ),
            })?;
        if !status.is_success() {
            if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
                return Err(crate::http_status_error(
                    "ptp",
                    status,
                    &headers,
                    "PTP verification failed with ",
                ));
            }
            let detail = sanitize_error_snippet(&body, &[user, key]);
            let suffix = if detail.is_empty() {
                String::new()
            } else {
                format!(": {detail}")
            };
            return Err(MonarrError::Indexer {
                indexer: "ptp".to_string(),
                message: format!("PTP verification failed with HTTP {status}{suffix}"),
            });
        }

        let json: Value = serde_json::from_str(&body).map_err(|_| MonarrError::Indexer {
            indexer: "ptp".to_string(),
            message:
                "PTP verification failed: expected JSON response (invalid credentials or blocked)"
                    .to_string(),
        })?;

        let has_auth_key = json
            .get("AuthKey")
            .and_then(|v| v.as_str())
            .is_some_and(|s| !s.trim().is_empty());
        let movies = json.get("Movies").and_then(|v| v.as_array());
        if !has_auth_key && movies.is_none() {
            return Err(MonarrError::Indexer {
                indexer: "ptp".to_string(),
                message: "PTP verification failed: response missing AuthKey and Movies".to_string(),
            });
        }

        Ok(serde_json::json!({
            "ok": true,
            "has_auth_key": has_auth_key,
            "movies_count": movies.map_or(0, Vec::len),
        }))
    }

    pub fn parse_ptp_json(
        indexer_id: &str,
        indexer_name: &str,
        base_url: &str,
        val: &Value,
    ) -> Vec<ReleaseCandidate> {
        let mut out = Vec::new();
        let base = base_url.trim_end_matches('/');
        let auth_key = val
            .get("AuthKey")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .unwrap_or_default();
        let pass_key = val
            .get("PassKey")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .unwrap_or_default();

        let Some(movies) = val.get("Movies").and_then(|v| v.as_array()) else {
            return out;
        };

        for movie in movies {
            let movie_title = movie
                .get("Title")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .unwrap_or("Unknown");
            let movie_year = movie.get("Year").and_then(parse_val_u64);
            let movie_imdb = movie
                .get("ImdbId")
                .and_then(parse_val_string)
                .and_then(|s| normalize_imdb(&s));

            let Some(torrents) = movie.get("Torrents").and_then(|v| v.as_array()) else {
                continue;
            };

            for t in torrents {
                let Some(tid) = t.get("Id").and_then(parse_val_u64).filter(|&id| id > 0) else {
                    continue;
                };

                let download_url = if !auth_key.is_empty() && !pass_key.is_empty() {
                    format!(
                        "{base}/torrents.php?action=download&id={tid}&authkey={auth_key}&torrent_pass={pass_key}"
                    )
                } else {
                    format!("{base}/torrents.php?action=download&id={tid}")
                };

                let quality = str_field(t, "Quality");
                let resolution = str_field(t, "Resolution");
                let codec = str_field(t, "Codec");
                let container = str_field(t, "Container");
                let source = str_field(t, "Source");
                let release_name = str_field(t, "ReleaseName");

                let title = if let Some(ref rn) = release_name {
                    rn.clone()
                } else {
                    synthesize_title(
                        movie_title,
                        movie_year,
                        resolution.as_deref(),
                        source.as_deref(),
                        codec.as_deref(),
                        container.as_deref(),
                    )
                };

                let mut extra = BTreeMap::new();
                if parse_bool_lenient(t.get("GoldenPopcorn")) {
                    extra.insert("golden_popcorn".to_string(), "true".to_string());
                }
                if parse_bool_lenient(t.get("Checked")) {
                    extra.insert("checked".to_string(), "true".to_string());
                }
                if parse_bool_lenient(t.get("Scene")) {
                    extra.insert("scene".to_string(), "true".to_string());
                }
                match t.get("Trumpable") {
                    Some(Value::Bool(true)) => {
                        extra.insert("trumpable".to_string(), "true".to_string());
                    }
                    Some(Value::Number(n)) if n.as_u64() == Some(1) => {
                        extra.insert("trumpable".to_string(), "true".to_string());
                    }
                    Some(Value::Array(reasons)) if !reasons.is_empty() => {
                        extra.insert("trumpable".to_string(), "true".to_string());
                        let joined = reasons
                            .iter()
                            .filter_map(|r| r.as_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .collect::<Vec<_>>()
                            .join(", ");
                        if !joined.is_empty() {
                            extra.insert("trumpable_reasons".to_string(), joined);
                        }
                    }
                    _ => {}
                }

                let freeleech_type = str_field(t, "FreeleechType");
                let fl_lower = freeleech_type
                    .as_deref()
                    .map(|s| s.trim().to_ascii_lowercase())
                    .unwrap_or_default();
                let (is_freeleech, download_volume_factor, upload_volume_factor) =
                    match fl_lower.as_str() {
                        "freeleech" => (true, 0.0, 1.0),
                        "neutral leech" => (true, 0.0, 0.0),
                        "half leech" => (false, 0.5, 1.0),
                        _ => (false, 1.0, 1.0),
                    };
                if let Some(ref fl) = freeleech_type {
                    if !fl_lower.is_empty() && fl_lower != "none" {
                        extra.insert("freeleech_type".to_string(), fl.clone());
                    }
                    if is_freeleech {
                        extra.insert(candidate_extra::FREELEECH.to_string(), "true".to_string());
                    }
                }
                if let Some(remaster) = str_field(t, "RemasterTitle") {
                    extra.insert(candidate_extra::EDITION.to_string(), remaster);
                }

                if let Some(q) = quality {
                    extra.insert("quality".to_string(), q);
                }
                if let Some(r) = resolution {
                    extra.insert("resolution".to_string(), r);
                }
                if let Some(c) = codec {
                    extra.insert("codec".to_string(), c);
                }
                if let Some(c) = container {
                    extra.insert("container".to_string(), c);
                }
                if let Some(s) = source {
                    extra.insert("source".to_string(), s);
                }

                let seeders = t
                    .get("Seeders")
                    .and_then(parse_val_u64)
                    .and_then(|n| u32::try_from(n).ok());
                let leechers = t
                    .get("Leechers")
                    .and_then(parse_val_u64)
                    .and_then(|n| u32::try_from(n).ok());
                let size_bytes = t.get("Size").and_then(parse_val_u64).unwrap_or(0);
                let published_at = t
                    .get("UploadTime")
                    .and_then(parse_val_string)
                    .and_then(|s| parse_ptp_time(&s));
                let imdb_id = t
                    .get("ImdbId")
                    .and_then(parse_val_string)
                    .and_then(|s| normalize_imdb(&s))
                    .or_else(|| movie_imdb.clone());

                out.push(ReleaseCandidate {
                    id: tid.to_string(),
                    indexer_id: indexer_id.to_string(),
                    indexer_name: indexer_name.to_string(),
                    title,
                    download_url,
                    info_hash: None,
                    size_bytes,
                    seeders,
                    leechers,
                    is_freeleech,
                    download_volume_factor,
                    upload_volume_factor,
                    published_at,
                    categories: vec![2000],
                    imdb_id,
                    tmdb_id: None,
                    tvdb_id: None,
                    protocol: "torrent".to_string(),
                    extra,
                });
            }
        }

        out
    }

    fn build_search_url(&self, query: &SearchQuery) -> Result<String> {
        let base_url =
            crate::validate_indexer_url_for_kind(self.base_url(), &self.cfg.id, self.cfg.kind)?;
        let base = base_url.as_str().trim_end_matches('/');
        let mut parsed =
            url::Url::parse(&format!("{base}/torrents.php")).map_err(|e| MonarrError::Indexer {
                indexer: self.cfg.id.clone(),
                message: format!("invalid PTP indexer url: {e}"),
            })?;
        let has_imdb = query.imdb_id.as_deref().and_then(normalize_imdb).is_some();
        let has_text = query
            .text
            .as_deref()
            .map(str::trim)
            .is_some_and(|s| !s.is_empty());
        let is_rss = !has_imdb && !has_text;
        {
            let mut qp = parsed.query_pairs_mut();
            qp.append_pair("action", "advanced");
            qp.append_pair("json", "noredirect");
            qp.append_pair("order_by", if is_rss { "time" } else { "seeders" });
            qp.append_pair("order_way", "desc");
            qp.append_pair("grouping", "0");

            if let Some(imdb) = query.imdb_id.as_deref().and_then(normalize_imdb) {
                qp.append_pair("searchstr", &imdb);
            } else if let Some(text) = query
                .text
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let (search_title, year_opt) = split_title_and_year(text);
                qp.append_pair("searchstr", &search_title);
                if let Some(year) = year_opt {
                    qp.append_pair("year", &year.to_string());
                }
            }
        }
        Ok(parsed.to_string())
    }
}

#[async_trait]
impl IndexerClient for PtpAdapter {
    fn id(&self) -> &str {
        &self.cfg.id
    }

    fn name(&self) -> &str {
        &self.cfg.name
    }

    fn kind_label(&self) -> &'static str {
        "ptp"
    }

    async fn search(&self, query: &SearchQuery) -> Result<Vec<ReleaseCandidate>> {
        let (api_user, api_key) = self.credentials()?;
        let url = self.build_search_url(query)?;
        let resp = crate::gate::send_req_gated(
            self.http
                .get(&url)
                .header("ApiUser", api_user)
                .header("ApiKey", api_key),
            self.cfg.proxy_url.as_deref(),
        )
        .await
        .map_err(|e| match e {
            crate::gate::GateSendError::Rejected(_) => e.into_monarr_error(&self.cfg.id),
            crate::gate::GateSendError::Transport(msg) => MonarrError::Indexer {
                indexer: self.cfg.id.clone(),
                message: scrub_secrets(
                    &format!("PTP request failed ({}): {msg}", redact_embedded_urls(&url)),
                    &[api_user, api_key],
                ),
            },
        })?;

        let status = resp.status();
        let headers = resp.headers().clone();
        let body = crate::read_bounded_text(resp, crate::MAX_INDEXER_RESPONSE_BYTES)
            .await
            .map_err(|e| MonarrError::Indexer {
                indexer: self.cfg.id.clone(),
                message: scrub_secrets(
                    &format!("PTP response read failed: {e}"),
                    &[api_user, api_key],
                ),
            })?;
        if !status.is_success() {
            if matches!(
                status,
                reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN
            ) {
                *self.auth_cache.write().await = None;
            }
            if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
                return Err(crate::http_status_error(
                    &self.cfg.id,
                    status,
                    &headers,
                    "PTP search failed with ",
                ));
            }
            let detail = sanitize_error_snippet(&body, &[api_user, api_key]);
            let suffix = if detail.is_empty() {
                String::new()
            } else {
                format!(": {detail}")
            };
            return Err(MonarrError::Indexer {
                indexer: self.cfg.id.clone(),
                message: format!("PTP search failed with HTTP {status}{suffix}"),
            });
        }

        let json: Value = serde_json::from_str(&body).map_err(|_| MonarrError::Indexer {
            indexer: self.cfg.id.clone(),
            message: "PTP search failed: expected JSON payload (authentication may have failed)"
                .to_string(),
        })?;

        self.cache_auth_keys_from_json(&json).await;

        Ok(Self::parse_ptp_json(
            &self.cfg.id,
            &self.cfg.name,
            self.base_url(),
            &json,
        ))
    }

    async fn test_connection(&self) -> Result<String> {
        let (api_user, api_key) = self.credentials()?;
        let base_url =
            crate::validate_indexer_url_for_kind(self.base_url(), &self.cfg.id, self.cfg.kind)?;
        let url = format!(
            "{}/torrents.php?action=advanced&json=noredirect&page=1",
            base_url.as_str().trim_end_matches('/')
        );
        let resp = crate::gate::send_req_gated(
            self.http
                .get(&url)
                .header("ApiUser", api_user)
                .header("ApiKey", api_key),
            self.cfg.proxy_url.as_deref(),
        )
        .await
        .map_err(|e| match e {
            crate::gate::GateSendError::Rejected(_) => e.into_monarr_error(&self.cfg.id),
            crate::gate::GateSendError::Transport(msg) => MonarrError::Indexer {
                indexer: self.cfg.id.clone(),
                message: scrub_secrets(
                    &format!("PTP verification request failed: {msg}"),
                    &[api_user, api_key],
                ),
            },
        })?;
        let status = resp.status();
        let headers = resp.headers().clone();
        let body = crate::read_bounded_text(resp, crate::MAX_INDEXER_RESPONSE_BYTES)
            .await
            .map_err(|e| MonarrError::Indexer {
                indexer: self.cfg.id.clone(),
                message: scrub_secrets(
                    &format!("PTP verification body read failed: {e}"),
                    &[api_user, api_key],
                ),
            })?;
        if !status.is_success() {
            if matches!(
                status,
                reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN
            ) {
                *self.auth_cache.write().await = None;
            }
            if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
                return Err(crate::http_status_error(
                    &self.cfg.id,
                    status,
                    &headers,
                    "PTP verification failed with ",
                ));
            }
            let detail = sanitize_error_snippet(&body, &[api_user, api_key]);
            let suffix = if detail.is_empty() {
                String::new()
            } else {
                format!(": {detail}")
            };
            return Err(MonarrError::Indexer {
                indexer: self.cfg.id.clone(),
                message: format!("PTP verification failed with HTTP {status}{suffix}"),
            });
        }
        let json: Value = serde_json::from_str(&body).map_err(|_| MonarrError::Indexer {
            indexer: self.cfg.id.clone(),
            message:
                "PTP verification failed: expected JSON response (invalid credentials or blocked)"
                    .to_string(),
        })?;
        let has_auth_key = json
            .get("AuthKey")
            .and_then(|v| v.as_str())
            .is_some_and(|s| !s.trim().is_empty());
        let movies = json.get("Movies").and_then(|v| v.as_array());
        if !has_auth_key && movies.is_none() {
            return Err(MonarrError::Indexer {
                indexer: self.cfg.id.clone(),
                message: "PTP verification failed: response missing AuthKey and Movies".to_string(),
            });
        }
        self.cache_auth_keys_from_json(&json).await;
        let count = movies.map_or(0, Vec::len);
        Ok(format!("PTP OK ({count} movies on page 1)"))
    }

    fn download_auth_headers(&self) -> Vec<(String, SecretString)> {
        match self.credentials() {
            Ok((u, k)) => vec![
                ("ApiUser".to_string(), SecretString::new(u)),
                ("ApiKey".to_string(), SecretString::new(k)),
            ],
            Err(_) => Vec::new(),
        }
    }

    async fn resolve_torrent_download(&self, torrent_id: &str) -> Result<ResolvedDownloadSpec> {
        let tid = torrent_id
            .trim()
            .parse::<u64>()
            .ok()
            .filter(|&id| id > 0)
            .ok_or_else(|| MonarrError::Indexer {
                indexer: self.cfg.id.clone(),
                message: format!("invalid PTP torrent_id '{torrent_id}'"),
            })?;
        let (auth_key, pass_key) = self.ensure_auth_keys().await?;
        let base = self.base_url();
        let url = format!(
            "{base}/torrents.php?action=download&id={tid}&authkey={}&torrent_pass={}",
            auth_key.expose_secret(),
            pass_key.expose_secret()
        );
        Ok(ResolvedDownloadSpec {
            url: SecretString::new(url),
            headers: self.download_auth_headers(),
            no_proxy: true,
        })
    }
}

fn str_field(obj: &Value, key: &str) -> Option<String> {
    obj.get(key)
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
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

fn split_title_and_year(text: &str) -> (String, Option<u16>) {
    let trimmed = text.trim();
    if let Some(open) = trimmed.rfind('(') {
        if trimmed.ends_with(')') && open > 0 {
            let inner = trimmed[open + 1..trimmed.len() - 1].trim();
            if inner.len() == 4 {
                if let Ok(year) = inner.parse::<u16>() {
                    if (1900..=2099).contains(&year) {
                        let prefix = trimmed[..open].trim();
                        if !prefix.is_empty() {
                            return (prefix.to_string(), Some(year));
                        }
                    }
                }
            }
        }
    }
    let mut parts = trimmed.rsplitn(2, char::is_whitespace);
    if let (Some(last), Some(rest)) = (parts.next(), parts.next()) {
        if last.len() == 4 {
            if let Ok(year) = last.parse::<u16>() {
                if (1900..=2099).contains(&year) && !rest.trim().is_empty() {
                    return (rest.trim().to_string(), Some(year));
                }
            }
        }
    }
    (trimmed.to_string(), None)
}

fn synthesize_title(
    movie_title: &str,
    year: Option<u64>,
    resolution: Option<&str>,
    source: Option<&str>,
    codec: Option<&str>,
    container: Option<&str>,
) -> String {
    let mut tags = Vec::new();
    for tag in [resolution, source, codec, container].into_iter().flatten() {
        if !tag.is_empty() {
            tags.push(tag);
        }
    }
    let base = match year {
        Some(y) => format!("{movie_title} ({y})"),
        None => movie_title.to_string(),
    };
    if tags.is_empty() {
        base
    } else {
        format!("{base} [{}]", tags.join(" "))
    }
}

fn parse_ptp_time(raw: &str) -> Option<DateTime<Utc>> {
    let trimmed = raw.trim();
    if let Ok(ts) = trimmed.parse::<i64>() {
        return DateTime::from_timestamp(ts, 0);
    }
    if let Ok(dt) = NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%d %H:%M:%S") {
        return Some(DateTime::<Utc>::from_naive_utc_and_offset(dt, Utc));
    }
    DateTime::parse_from_rfc3339(trimmed)
        .ok()
        .map(|d| d.with_timezone(&Utc))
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

fn sanitize_error_snippet(body: &str, secrets: &[&str]) -> String {
    let normalized = body.split_whitespace().collect::<Vec<_>>().join(" ");
    let scrubbed = scrub_secrets(&normalized, secrets);
    let mut out = String::new();
    for ch in scrubbed.chars().take(200) {
        out.push(ch);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        extract::Query,
        http::{HeaderMap, StatusCode},
        routing::get,
        Json, Router,
    };
    use monarr_core::config::IndexerKind;
    use monarr_core::SecretString;
    use std::collections::HashMap;
    use tokio::net::TcpListener;

    fn test_http() -> Client {
        Client::builder().no_proxy().build().unwrap()
    }

    fn make_cfg(url: String) -> IndexerConfig {
        IndexerConfig {
            id: "ptp-native".into(),
            name: "PassThePopcorn".into(),
            kind: IndexerKind::Ptp,
            url,
            api_key: Some(SecretString::new("ptp-secret-api-key-999")),
            api_user: Some(SecretString::new("ptp-secret-api-user-111")),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn ptp_imdb_search_maps_fields_and_redacts_secrets() {
        let app = Router::new().route(
            "/torrents.php",
            get(|headers: HeaderMap, Query(params): Query<HashMap<String, String>>| async move {
                let api_user = headers.get("apiuser").and_then(|v| v.to_str().ok());
                let api_key = headers.get("apikey").and_then(|v| v.to_str().ok());
                if api_user != Some("ptp-secret-api-user-111")
                    || api_key != Some("ptp-secret-api-key-999")
                {
                    return (StatusCode::UNAUTHORIZED, Json(serde_json::json!({})));
                }
                assert_eq!(params.get("action").map(String::as_str), Some("advanced"));
                assert_eq!(params.get("json").map(String::as_str), Some("noredirect"));
                assert_eq!(params.get("order_by").map(String::as_str), Some("seeders"));
                assert_eq!(params.get("order_way").map(String::as_str), Some("desc"));
                assert_eq!(params.get("grouping").map(String::as_str), Some("0"));
                assert_eq!(params.get("searchstr").map(String::as_str), Some("tt15239678"));

                (
                    StatusCode::OK,
                    Json(serde_json::json!({
                        "AuthKey": "ptp_authkey_secret_abc",
                        "PassKey": "ptp_passkey_secret_xyz",
                        "Movies": [{
                            "Title": "Dune: Part Two",
                            "Year": "2024",
                            "ImdbId": "15239678",
                            "Torrents": [
                                {
                                    "Id": 9001,
                                    "ReleaseName": "Dune.Part.Two.2024.2160p.UHD.BluRay.REMUX-FraMeSToR",
                                    "Quality": "Ultra High Definition",
                                    "Resolution": "2160p",
                                    "Codec": "H.265",
                                    "Container": "MKV",
                                    "Source": "Blu-ray",
                                    "Seeders": "88",
                                    "Leechers": "4",
                                    "Size": "75161927680",
                                    "UploadTime": "2024-05-14 12:30:00",
                                    "GoldenPopcorn": true,
                                    "Checked": true,
                                    "Trumpable": false,
                                    "Scene": false,
                                    "FreeleechType": "Freeleech"
                                },
                                {
                                    "Id": 9002,
                                    "Resolution": "1080p",
                                    "Codec": "x264",
                                    "Container": "MKV",
                                    "Source": "Blu-ray",
                                    "Seeders": 12,
                                    "Leechers": 1,
                                    "Size": 12000000000u64,
                                    "UploadTime": "2024-05-15 01:00:00",
                                    "GoldenPopcorn": false,
                                    "Checked": false,
                                    "Trumpable": ["No English subtitles"],
                                    "Scene": true,
                                    "FreeleechType": ""
                                }
                            ]
                        }]
                    })),
                )
            }),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let adapter = PtpAdapter::new(make_cfg(format!("http://{addr}")), test_http());
        let results = adapter
            .search(&SearchQuery {
                imdb_id: Some("tt15239678".into()),
                ..Default::default()
            })
            .await
            .unwrap();

        assert_eq!(results.len(), 2);
        let first = &results[0];
        assert_eq!(first.protocol, "torrent");
        assert_eq!(
            first.title,
            "Dune.Part.Two.2024.2160p.UHD.BluRay.REMUX-FraMeSToR"
        );
        assert_eq!(
            first.download_url,
            format!(
                "http://{addr}/torrents.php?action=download&id=9001&authkey=ptp_authkey_secret_abc&torrent_pass=ptp_passkey_secret_xyz"
            )
        );
        assert!(first.is_freeleech);
        assert_eq!(first.download_volume_factor, 0.0);
        assert_eq!(first.seeders, Some(88));
        assert_eq!(first.leechers, Some(4));
        assert_eq!(first.size_bytes, 75_161_927_680);
        assert_eq!(first.imdb_id.as_deref(), Some("tt15239678"));
        assert_eq!(
            first.extra.get("golden_popcorn").map(String::as_str),
            Some("true")
        );
        assert_eq!(first.extra.get("checked").map(String::as_str), Some("true"));
        assert_eq!(
            first.extra.get("freeleech_type").map(String::as_str),
            Some("Freeleech")
        );
        assert_eq!(
            first.extra.get("resolution").map(String::as_str),
            Some("2160p")
        );
        assert_eq!(first.extra.get("codec").map(String::as_str), Some("H.265"));
        assert_eq!(
            first.extra.get("container").map(String::as_str),
            Some("MKV")
        );
        assert_eq!(
            first.extra.get("source").map(String::as_str),
            Some("Blu-ray")
        );
        assert!(first.published_at.is_some());

        let second = &results[1];
        assert_eq!(
            second.title,
            "Dune: Part Two (2024) [1080p Blu-ray x264 MKV]"
        );
        assert!(!second.is_freeleech);
        assert_eq!(second.download_volume_factor, 1.0);
        assert_eq!(
            second.extra.get("trumpable").map(String::as_str),
            Some("true")
        );
        assert_eq!(second.extra.get("scene").map(String::as_str), Some("true"));
    }

    #[tokio::test]
    async fn ptp_text_search_parses_year_and_verify_credentials_never_leaks_secrets() {
        let app = Router::new().route(
            "/torrents.php",
            get(
                |headers: HeaderMap, Query(params): Query<HashMap<String, String>>| async move {
                    let api_user = headers.get("apiuser").and_then(|v| v.to_str().ok());
                    let api_key = headers.get("apikey").and_then(|v| v.to_str().ok());
                    if api_user != Some("good-user") || api_key != Some("good-key") {
                        return (
                            StatusCode::FORBIDDEN,
                            "<html>Login required</html>".to_string(),
                        );
                    }
                    if params.get("page").map(String::as_str) == Some("1") {
                        return (
                            StatusCode::OK,
                            serde_json::json!({
                                "AuthKey": "secret_auth_val",
                                "PassKey": "secret_pass_val",
                                "Movies": []
                            })
                            .to_string(),
                        );
                    }
                    assert_eq!(
                        params.get("searchstr").map(String::as_str),
                        Some("The Matrix")
                    );
                    assert_eq!(params.get("year").map(String::as_str), Some("1999"));
                    (
                        StatusCode::OK,
                        serde_json::json!({
                            "AuthKey": "secret_auth_val",
                            "PassKey": "secret_pass_val",
                            "Movies": []
                        })
                        .to_string(),
                    )
                },
            ),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let http = test_http();
        let base = format!("http://{addr}");

        let ok = PtpAdapter::verify_credentials(&http, "good-user", "good-key", Some(&base))
            .await
            .unwrap();
        assert_eq!(ok.get("ok").and_then(|v| v.as_bool()), Some(true));
        let ok_str = ok.to_string();
        assert!(!ok_str.contains("secret_auth_val"));
        assert!(!ok_str.contains("secret_pass_val"));
        assert!(!ok_str.contains("good-user"));
        assert!(!ok_str.contains("good-key"));

        let err =
            PtpAdapter::verify_credentials(&http, "bad_user_secret", "bad_key_secret", Some(&base))
                .await
                .unwrap_err()
                .to_string();
        assert!(!err.contains("bad_user_secret"));
        assert!(!err.contains("bad_key_secret"));
        assert!(!err.contains("secret_auth_val"));
        assert!(!err.contains("secret_pass_val"));

        let mut cfg = make_cfg(base);
        cfg.api_user = Some(SecretString::new("good-user"));
        cfg.api_key = Some(SecretString::new("good-key"));
        let adapter = PtpAdapter::new(cfg, http);
        assert_eq!(adapter.kind_label(), "ptp");
        let empty = adapter
            .search(&SearchQuery {
                text: Some("The Matrix (1999)".into()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(empty.is_empty());
        assert!(adapter.test_connection().await.unwrap().contains("PTP OK"));
    }

    #[tokio::test]
    async fn ptp_rss_uses_order_by_time_and_4xx_errors_surface_sanitized_reason() {
        let app = Router::new().route(
            "/torrents.php",
            get(
                |headers: HeaderMap, Query(params): Query<HashMap<String, String>>| async move {
                    let api_key = headers
                        .get("apikey")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    if api_key == "bad-secret-key" {
                        return (
                            StatusCode::BAD_REQUEST,
                            "{\"Status\":\"Error\",\"Message\":\"invalid key bad-secret-key\"}"
                                .to_string(),
                        );
                    }
                    assert_eq!(params.get("order_by").map(String::as_str), Some("time"));
                    assert!(!params.contains_key("searchstr"));
                    (
                        StatusCode::OK,
                        serde_json::json!({
                            "AuthKey": "a",
                            "PassKey": "p",
                            "Movies": []
                        })
                        .to_string(),
                    )
                },
            ),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let http = test_http();
        let base = format!("http://{addr}");
        let mut cfg = make_cfg(base);
        cfg.api_user = Some(SecretString::new("u-1"));
        cfg.api_key = Some(SecretString::new("good-key"));
        let adapter = PtpAdapter::new(cfg.clone(), http.clone());
        let rss = adapter.search(&SearchQuery::default()).await.unwrap();
        assert!(rss.is_empty());

        cfg.api_key = Some(SecretString::new("bad-secret-key"));
        let err = PtpAdapter::new(cfg, http)
            .search(&SearchQuery::default())
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("HTTP 400"));
        assert!(err.contains("invalid key"));
        assert!(!err.contains("bad-secret-key"));
    }

    #[tokio::test]
    async fn ptp_rejects_identical_api_user_and_api_key_locally() {
        let http = test_http();
        let err = PtpAdapter::verify_credentials(
            &http,
            "duplicate-token-sSAo",
            "duplicate-token-sSAo",
            Some("http://127.0.0.1:1"),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("cannot be identical"),
            "unexpected error: {err}"
        );

        let mut cfg = make_cfg("http://127.0.0.1:1".into());
        cfg.api_user = Some(SecretString::new("duplicate-token-sSAo"));
        cfg.api_key = Some(SecretString::new("duplicate-token-sSAo"));
        let search_err = PtpAdapter::new(cfg, http)
            .search(&SearchQuery::default())
            .await
            .unwrap_err()
            .to_string();
        assert!(
            search_err.contains("identical ApiUser and ApiKey"),
            "unexpected search error: {search_err}"
        );
    }

    #[test]
    fn idx12_ptp_half_leech_is_not_freeleech() {
        let payload = serde_json::json!({
            "AuthKey": "ak",
            "PassKey": "pk",
            "Movies": [{
                "Title": "Example Movie",
                "Year": "2024",
                "ImdbId": "1234567",
                "Torrents": [
                    { "Id": 1, "ReleaseName": "Half", "Size": 1000, "FreeleechType": "Half Leech" },
                    { "Id": 2, "ReleaseName": "Free", "Size": 1000, "FreeleechType": "Freeleech" },
                    { "Id": 3, "ReleaseName": "Neut", "Size": 1000, "FreeleechType": "Neutral Leech" }
                ]
            }]
        });
        let items = PtpAdapter::parse_ptp_json("ptp", "PTP", "https://passthepopcorn.me", &payload);
        assert_eq!(items.len(), 3);
        let half = items.iter().find(|c| c.id == "1").unwrap();
        assert!(!half.is_freeleech);
        assert_eq!(half.download_volume_factor, 0.5);
        assert_eq!(half.upload_volume_factor, 1.0);
        let free = items.iter().find(|c| c.id == "2").unwrap();
        assert!(free.is_freeleech);
        assert_eq!(free.download_volume_factor, 0.0);
        assert_eq!(free.upload_volume_factor, 1.0);
        let neut = items.iter().find(|c| c.id == "3").unwrap();
        assert!(neut.is_freeleech);
        assert_eq!(neut.download_volume_factor, 0.0);
        assert_eq!(neut.upload_volume_factor, 0.0);
    }
}
