use crate::categories::{avistaz_newznab_to_type, avistaz_type_to_newznab};
use async_trait::async_trait;
use chrono::{DateTime, NaiveDateTime, Utc};
use monarr_core::config::IndexerConfig;
use monarr_core::{
    redact_embedded_urls, IndexerClient, MonarrError, ReleaseCandidate, ResolvedDownloadSpec,
    Result, SearchQuery, SecretString,
};
use reqwest::{Client, StatusCode};
use serde_json::Value;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};
use tokio::sync::RwLock;

const AVISTAZ_DEFAULT_BASE_URL: &str = "https://avistaz.to";
const TOKEN_TTL: Duration = Duration::from_secs(45 * 60);
const MIN_TOKEN_TTL: Duration = Duration::from_secs(60);
const MAX_TOKEN_TTL: Duration = Duration::from_secs(60 * 60);

pub struct AvistazAdapter {
    cfg: IndexerConfig,
    http: Client,
    token_cache: RwLock<Option<(SecretString, Instant, Duration)>>,
}

impl AvistazAdapter {
    pub fn new(cfg: IndexerConfig, http: Client) -> Self {
        Self {
            cfg,
            http,
            token_cache: RwLock::new(None),
        }
    }

    fn base_url(&self) -> &str {
        let trimmed = self.cfg.url.trim().trim_end_matches('/');
        if trimmed.is_empty() {
            AVISTAZ_DEFAULT_BASE_URL
        } else {
            trimmed
        }
    }

    fn credentials(&self) -> Result<(&str, &str, &str)> {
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
                    "AvistaZ indexer '{}' requires a non-empty username (api_user)",
                    self.cfg.id
                ))
            })?;
        let password = self
            .cfg
            .passkey
            .as_ref()
            .map(|s| s.expose_secret().trim())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                self.cfg
                    .extra_params
                    .get("password")
                    .map(String::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
            .ok_or_else(|| {
                MonarrError::Config(format!(
                    "AvistaZ indexer '{}' requires a non-empty password (passkey)",
                    self.cfg.id
                ))
            })?;
        let pid = self
            .cfg
            .extra_params
            .get("pid")
            .map(String::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                self.cfg
                    .api_key
                    .as_ref()
                    .map(|s| s.expose_secret().trim())
                    .filter(|s| !s.is_empty())
            })
            .ok_or_else(|| {
                MonarrError::Config(format!(
                    "AvistaZ indexer '{}' requires a non-empty pid (extra_params[\"pid\"] or api_key)",
                    self.cfg.id
                ))
            })?;
        Ok((username, password, pid))
    }

    async fn exchange_token(
        http: &Client,
        base_url: &str,
        indexer_id: &str,
        username: &str,
        password: &str,
        pid: &str,
        proxy_url: Option<&str>,
    ) -> Result<(SecretString, Duration)> {
        let validated = crate::validate_indexer_url_for_kind(
            base_url,
            indexer_id,
            monarr_core::config::IndexerKind::Avistaz,
        )?;
        let auth_url = format!(
            "{}/api/v1/jackett/auth",
            validated.as_str().trim_end_matches('/')
        );
        let secrets = [username, password, pid];
        let resp = crate::gate::send_req_gated(
            http.post(&auth_url).form(&[
                ("username", username),
                ("password", password),
                ("pid", pid),
            ]),
            proxy_url,
        )
        .await
        .map_err(|e| match e {
            crate::gate::GateSendError::Rejected(_) => e.into_monarr_error(indexer_id),
            crate::gate::GateSendError::Transport(msg) => MonarrError::Indexer {
                indexer: indexer_id.to_string(),
                message: scrub_secrets(&format!("AvistaZ auth request failed: {msg}"), &secrets),
            },
        })?;

        if !resp.status().is_success() {
            return Err(crate::http_status_error(
                indexer_id,
                resp.status(),
                resp.headers(),
                "AvistaZ auth failed with ",
            ));
        }

        let json: Value =
            monarr_kernel::http::read_bounded_json(resp, crate::MAX_INDEXER_RESPONSE_BYTES)
                .await
                .map_err(|e| MonarrError::Indexer {
                    indexer: indexer_id.to_string(),
                    message: scrub_secrets(
                        &format!("AvistaZ auth JSON parse failed: {e}"),
                        &secrets,
                    ),
                })?;

        let token = json
            .get("token")
            .or_else(|| json.get("access_token"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| MonarrError::Indexer {
                indexer: indexer_id.to_string(),
                message: "AvistaZ auth response missing token".to_string(),
            })?;

        let ttl = json
            .get("expiry")
            .or_else(|| json.get("expires_in"))
            .and_then(|v| {
                if let Some(secs) = parse_val_u64(v) {
                    // Distinguish Unix epoch timestamp vs delta seconds.
                    let now_secs = Utc::now().timestamp().max(0) as u64;
                    let delta = if secs > now_secs {
                        secs.saturating_sub(now_secs)
                    } else {
                        secs
                    };
                    Some(Duration::from_secs(delta))
                } else {
                    v.as_str().and_then(parse_avistaz_time).map(|dt| {
                        let delta = (dt - Utc::now()).num_seconds().max(0) as u64;
                        Duration::from_secs(delta)
                    })
                }
            })
            .map(|d| d.clamp(MIN_TOKEN_TTL, MAX_TOKEN_TTL))
            .unwrap_or(TOKEN_TTL);

        Ok((SecretString::new(token), ttl))
    }

    async fn get_bearer_token(&self, force_refresh: bool) -> Result<SecretString> {
        if !force_refresh {
            let guard = self.token_cache.read().await;
            if let Some((ref tok, cached_at, ttl)) = *guard {
                if cached_at.elapsed() < ttl {
                    return Ok(tok.clone());
                }
            }
        }

        let (username, password, pid) = self.credentials()?;
        let mut guard = self.token_cache.write().await;
        if !force_refresh {
            if let Some((ref tok, cached_at, ttl)) = *guard {
                if cached_at.elapsed() < ttl {
                    return Ok(tok.clone());
                }
            }
        }

        let (token, ttl) = Self::exchange_token(
            &self.http,
            self.base_url(),
            &self.cfg.id,
            username,
            password,
            pid,
            self.cfg.proxy_url.as_deref(),
        )
        .await?;
        *guard = Some((token.clone(), Instant::now(), ttl));
        Ok(token)
    }

    pub async fn verify_credentials(
        http: &Client,
        username: &str,
        password: &str,
        pid: &str,
        base_url: Option<&str>,
    ) -> Result<Value> {
        let user = username.trim();
        let pass = password.trim();
        let p = pid.trim();
        if user.is_empty() || pass.is_empty() || p.is_empty() {
            return Err(MonarrError::Config(
                "AvistaZ requires username, password, and pid".to_string(),
            ));
        }
        let base = base_url
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.trim_end_matches('/'))
            .unwrap_or(AVISTAZ_DEFAULT_BASE_URL);
        let _token = Self::exchange_token(http, base, "avistaz", user, pass, p, None).await?;
        Ok(serde_json::json!({
            "ok": true,
            "authenticated": true,
        }))
    }

    pub fn parse_avistaz_json(
        indexer_id: &str,
        indexer_name: &str,
        val: &Value,
    ) -> Vec<ReleaseCandidate> {
        let mut out = Vec::new();
        let Some(items) = val.get("data").and_then(|v| v.as_array()) else {
            return out;
        };

        for item in items {
            let title = item
                .get("file_name")
                .or_else(|| item.get("title"))
                .or_else(|| item.get("name"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .unwrap_or_default()
                .to_string();
            let download_url = item
                .get("download")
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
            let size_bytes = item.get("file_size").and_then(parse_val_u64).unwrap_or(0);
            let seeders = item
                .get("seed")
                .and_then(parse_val_u64)
                .and_then(|n| u32::try_from(n).ok());
            let leechers = item
                .get("leech")
                .and_then(parse_val_u64)
                .and_then(|n| u32::try_from(n).ok());

            let dl_factor = item
                .get("download_multiply")
                .and_then(parse_val_f64)
                .unwrap_or(1.0);
            let ul_factor = item
                .get("upload_multiply")
                .and_then(parse_val_f64)
                .unwrap_or(1.0);
            let is_freeleech = dl_factor == 0.0;

            let movie_tv = item.get("movie_tv");
            let imdb_id = movie_tv
                .and_then(|m| m.get("imdb"))
                .and_then(parse_val_string)
                .and_then(|s| normalize_imdb(&s));
            let tmdb_id = movie_tv
                .and_then(|m| m.get("tmdb"))
                .and_then(parse_val_u64)
                .filter(|&id| id > 0);
            let tvdb_id = movie_tv
                .and_then(|m| m.get("tvdb"))
                .and_then(parse_val_u64)
                .filter(|&id| id > 0);
            let published_at = item
                .get("created_at")
                .and_then(|v| v.as_str())
                .and_then(parse_avistaz_time);
            let id = item
                .get("id")
                .and_then(parse_val_string)
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());

            let categories = item
                .get("type")
                .and_then(parse_val_string)
                .map(|t| avistaz_type_to_newznab(&t))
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
                download_volume_factor: dl_factor,
                upload_volume_factor: ul_factor,
                published_at,
                categories,
                imdb_id,
                tmdb_id,
                tvdb_id,
                protocol: "torrent".to_string(),
                extra: BTreeMap::new(),
            });
        }

        out
    }

    fn build_search_url(&self, query: &SearchQuery) -> Result<String> {
        let base = self.base_url();
        let mut parsed =
            url::Url::parse(&format!("{base}/api/v1/jackett/torrents")).map_err(|e| {
                MonarrError::Indexer {
                    indexer: self.cfg.id.clone(),
                    message: format!("invalid AvistaZ url: {e}"),
                }
            })?;
        {
            let mut qp = parsed.query_pairs_mut();
            qp.append_pair("in", "1");
            if let Some(text) = query
                .text
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                qp.append_pair("search", text);
            }
            if let Some(imdb) = query.imdb_id.as_deref().and_then(normalize_imdb) {
                qp.append_pair("imdb", &imdb);
            }
            if let Some(tvdb) = query.tvdb_id.filter(|&id| id > 0) {
                qp.append_pair("tvdb", &tvdb.to_string());
            }
            if let Some(tmdb) = query.tmdb_id.filter(|&id| id > 0) {
                qp.append_pair("tmdb", &tmdb.to_string());
            }
            let cats = if !query.categories.is_empty() {
                &query.categories
            } else {
                &self.cfg.categories
            };
            if let Some(avz_type) = avistaz_newznab_to_type(cats, query.kind) {
                qp.append_pair("type", avz_type);
            }
        }
        Ok(parsed.to_string())
    }
}

#[async_trait]
impl IndexerClient for AvistazAdapter {
    fn id(&self) -> &str {
        &self.cfg.id
    }

    fn name(&self) -> &str {
        &self.cfg.name
    }

    fn kind_label(&self) -> &'static str {
        "avistaz"
    }

    async fn search(&self, query: &SearchQuery) -> Result<Vec<ReleaseCandidate>> {
        let _ = crate::validate_indexer_url_for_kind(self.base_url(), &self.cfg.id, self.cfg.kind)?;
        let url = self.build_search_url(query)?;
        let (username, password, pid) = self.credentials()?;
        let secrets = [username, password, pid];

        let mut token = self.get_bearer_token(false).await?;
        let mut resp = crate::gate::send_req_gated(
            self.http.get(&url).bearer_auth(token.expose_secret()),
            self.cfg.proxy_url.as_deref(),
        )
        .await
        .map_err(|e| match e {
            crate::gate::GateSendError::Rejected(_) => e.into_monarr_error(&self.cfg.id),
            crate::gate::GateSendError::Transport(msg) => MonarrError::Indexer {
                indexer: self.cfg.id.clone(),
                message: scrub_secrets(
                    &format!("AvistaZ search request failed: {msg}"),
                    &[token.expose_secret(), username, password, pid],
                ),
            },
        })?;

        if resp.status() == StatusCode::UNAUTHORIZED {
            token = self.get_bearer_token(true).await?;
            resp = crate::gate::send_req_gated(
                self.http.get(&url).bearer_auth(token.expose_secret()),
                self.cfg.proxy_url.as_deref(),
            )
            .await
            .map_err(|e| match e {
                crate::gate::GateSendError::Rejected(_) => e.into_monarr_error(&self.cfg.id),
                crate::gate::GateSendError::Transport(msg) => MonarrError::Indexer {
                    indexer: self.cfg.id.clone(),
                    message: scrub_secrets(
                        &format!("AvistaZ retry request failed: {msg}"),
                        &[token.expose_secret(), username, password, pid],
                    ),
                },
            })?;
        }

        if !resp.status().is_success() {
            return Err(crate::http_status_error(
                &self.cfg.id,
                resp.status(),
                resp.headers(),
                "AvistaZ search failed with ",
            ));
        }

        let json: Value =
            monarr_kernel::http::read_bounded_json(resp, crate::MAX_INDEXER_RESPONSE_BYTES)
                .await
                .map_err(|e| MonarrError::Indexer {
                    indexer: self.cfg.id.clone(),
                    message: scrub_secrets(&format!("AvistaZ JSON parse failed: {e}"), &secrets),
                })?;

        if let Some(err_msg) = json
            .get("error")
            .or_else(|| json.get("message"))
            .and_then(|v| v.as_str())
            .filter(|_| !json.get("data").is_some_and(Value::is_array))
        {
            return Err(MonarrError::Indexer {
                indexer: self.cfg.id.clone(),
                message: scrub_secrets(&format!("AvistaZ API error: {err_msg}"), &secrets),
            });
        }
        if !json.get("data").is_some_and(Value::is_array) {
            return Err(MonarrError::Indexer {
                indexer: self.cfg.id.clone(),
                message: "AvistaZ search response missing 'data' array".to_string(),
            });
        }

        Ok(Self::parse_avistaz_json(
            &self.cfg.id,
            &self.cfg.name,
            &json,
        ))
    }

    async fn test_connection(&self) -> Result<String> {
        let _ = self.get_bearer_token(true).await?;
        Ok("AvistaZ OK (token issued)".to_string())
    }

    async fn resolve_torrent_download(&self, torrent_id: &str) -> Result<ResolvedDownloadSpec> {
        let tid = torrent_id
            .trim()
            .parse::<u64>()
            .ok()
            .filter(|&id| id > 0)
            .ok_or_else(|| MonarrError::Indexer {
                indexer: self.cfg.id.clone(),
                message: format!("invalid AvistaZ torrent_id '{torrent_id}'"),
            })?;
        let (_, _, pid) = self.credentials()?;
        let base = self.base_url();
        Ok(ResolvedDownloadSpec {
            url: SecretString::new(format!("{base}/rss/download/{tid}/{pid}")),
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

fn parse_val_f64(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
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

fn parse_avistaz_time(raw: &str) -> Option<DateTime<Utc>> {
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
    use axum::{
        extract::Query,
        http::{HeaderMap, StatusCode},
        routing::{get, post},
        Form, Json, Router,
    };
    use monarr_core::config::IndexerKind;
    use monarr_core::SecretString;
    use std::collections::HashMap;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    use tokio::net::TcpListener;

    fn test_http() -> Client {
        Client::builder().no_proxy().build().unwrap()
    }

    fn make_cfg(url: String) -> IndexerConfig {
        let mut extra_params = BTreeMap::new();
        extra_params.insert("pid".to_string(), "avz_secret_pid_456".to_string());
        IndexerConfig {
            id: "avistaz-native".into(),
            name: "AvistaZ".into(),
            kind: IndexerKind::Avistaz,
            url,
            api_user: Some(SecretString::new("avz_secret_user")),
            passkey: Some(SecretString::new("avz_secret_pass")),
            extra_params,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn avistaz_caches_bearer_token_and_parses_search_results() {
        let auth_calls = Arc::new(AtomicUsize::new(0));
        let auth_calls_srv = Arc::clone(&auth_calls);

        let app = Router::new()
            .route(
                "/api/v1/jackett/auth",
                post(move |Form(form): Form<HashMap<String, String>>| {
                    let calls = Arc::clone(&auth_calls_srv);
                    async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        if form.get("username").map(String::as_str) != Some("avz_secret_user")
                            || form.get("password").map(String::as_str) != Some("avz_secret_pass")
                            || form.get("pid").map(String::as_str) != Some("avz_secret_pid_456")
                        {
                            return (StatusCode::UNAUTHORIZED, Json(serde_json::json!({})));
                        }
                        (
                            StatusCode::OK,
                            Json(serde_json::json!({
                                "token": "avz_bearer_token_secret_xyz",
                                "expiry": 3600
                            })),
                        )
                    }
                }),
            )
            .route(
                "/api/v1/jackett/torrents",
                get(|headers: HeaderMap, Query(params): Query<HashMap<String, String>>| async move {
                    let auth = headers.get("authorization").and_then(|v| v.to_str().ok());
                    if auth != Some("Bearer avz_bearer_token_secret_xyz") {
                        return (StatusCode::UNAUTHORIZED, Json(serde_json::json!({})));
                    }
                    assert_eq!(params.get("in").map(String::as_str), Some("1"));
                    assert_eq!(params.get("imdb").map(String::as_str), Some("tt6751668"));
                    (
                        StatusCode::OK,
                        Json(serde_json::json!({
                            "data": [
                                {
                                    "id": 31337,
                                    "file_name": "Parasite.2019.1080p.BluRay.x264-CHD",
                                    "download": "https://avistaz.to/rss/download/31337/avz_secret_pid_456",
                                    "info_hash": "1122334455667788990011223344556677889900",
                                    "file_size": 14500000000u64,
                                    "seed": 44,
                                    "leech": 2,
                                    "download_multiply": 0,
                                    "upload_multiply": 2,
                                    "created_at": "2019-10-01 14:00:00",
                                    "movie_tv": {
                                        "imdb": "tt6751668",
                                        "tmdb": 496243,
                                        "tvdb": null
                                    }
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
        let adapter = AvistazAdapter::new(make_cfg(base.clone()), test_http());
        assert_eq!(adapter.kind_label(), "avistaz");

        let q = SearchQuery {
            imdb_id: Some("tt6751668".into()),
            ..Default::default()
        };
        let r1 = adapter.search(&q).await.unwrap();
        let r2 = adapter.search(&q).await.unwrap();
        assert_eq!(r1.len(), 1);
        assert_eq!(r2.len(), 1);
        // Token must be cached across both searches.
        assert_eq!(auth_calls.load(Ordering::SeqCst), 1);

        let item = &r1[0];
        assert_eq!(item.title, "Parasite.2019.1080p.BluRay.x264-CHD");
        assert!(item.is_freeleech);
        assert_eq!(item.download_volume_factor, 0.0);
        assert_eq!(item.upload_volume_factor, 2.0);
        assert_eq!(item.seeders, Some(44));
        assert_eq!(item.leechers, Some(2));
        assert_eq!(item.imdb_id.as_deref(), Some("tt6751668"));
        assert_eq!(item.tmdb_id, Some(496243));
        assert!(item.published_at.is_some());

        let err = AvistazAdapter::verify_credentials(
            &test_http(),
            "bad_avz_user",
            "bad_avz_pass",
            "bad_avz_pid",
            Some(&base),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(!err.contains("bad_avz_pass"));
        assert!(!err.contains("bad_avz_pid"));
    }

    #[tokio::test]
    async fn idx07_idx20_avistaz_errors_on_api_failure_and_honors_expiry_and_secret() {
        let app = Router::new()
            .route(
                "/api/v1/jackett/auth",
                post(|| async {
                    axum::Json(serde_json::json!({
                        "token": "secret-avz-tok",
                        "expires_in": 120
                    }))
                }),
            )
            .route(
                "/api/v1/jackett/torrents",
                get(|| async {
                    axum::Json(serde_json::json!({
                        "error": "rate limited by avistaz"
                    }))
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let mut cfg = IndexerConfig {
            id: "avz-err".into(),
            name: "AvistaZ".into(),
            kind: IndexerKind::Avistaz,
            url: base,
            api_user: Some(SecretString::new("user1")),
            passkey: Some(SecretString::new("pass1")),
            ..Default::default()
        };
        cfg.extra_params.insert("pid".into(), "pid1".into());
        let adapter = AvistazAdapter::new(cfg, test_http());
        let err = adapter.search(&SearchQuery::default()).await.unwrap_err();
        assert!(err.to_string().contains("rate limited"), "got: {err}");
        let cached = adapter.token_cache.read().await;
        let (tok, _, ttl) = cached.as_ref().unwrap();
        assert_eq!(tok.expose_secret(), "secret-avz-tok");
        assert_eq!(ttl.as_secs(), 120);

        srv.abort();
    }
}
