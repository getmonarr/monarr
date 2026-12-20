use monarr_core::{redact_url_secrets, MonarrError, Result};
use monarr_db::horizon::HorizonSourceStateRow;
use monarr_db::Database;
use monarr_kernel::http::{
    read_bounded_bytes, redact_error, validate_http_url_with_policy, IpScopePolicy,
    SsrfValidatingResolver,
};
use monarr_kernel::{CircuitBreaker, TokenBucket};
use reqwest::header::{
    CONTENT_LENGTH, ETAG, IF_MODIFIED_SINCE, IF_NONE_MATCH, LAST_MODIFIED, LOCATION, USER_AGENT,
};
use reqwest::redirect::Policy;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use url::Url;

const MAX_HORIZON_REDIRECT_HOPS: usize = 5;

fn origin_key(url: &Url) -> (String, String, u16) {
    (
        url.scheme().to_ascii_lowercase(),
        url.host_str().unwrap_or_default().to_ascii_lowercase(),
        url.port_or_known_default().unwrap_or(0),
    )
}

#[derive(Debug, Clone)]
pub enum FetchOutcome {
    NotModified,
    Fetched {
        body: String,
        etag: Option<String>,
        last_modified: Option<String>,
    },
}

#[derive(Clone)]
pub struct PoliteHttpClient {
    client: reqwest::Client,
    user_agent: String,
    max_body_bytes: usize,
    buckets: Arc<Mutex<HashMap<String, TokenBucket>>>,
    breakers: Arc<Mutex<HashMap<String, CircuitBreaker>>>,
}

impl PoliteHttpClient {
    pub fn new(user_agent: String, max_body_bytes: usize) -> Result<Self> {
        Self::new_with_policy(user_agent, max_body_bytes, IpScopePolicy::PublicOnly)
    }

    fn new_with_policy(
        user_agent: String,
        max_body_bytes: usize,
        policy: IpScopePolicy,
    ) -> Result<Self> {
        let resolver = match policy {
            IpScopePolicy::PublicOnly => SsrfValidatingResolver::public_only(),
            IpScopePolicy::AllowPrivateButBlockMetadata => {
                SsrfValidatingResolver::allow_private_block_metadata()
            }
        };
        let client = reqwest::Client::builder()
            .no_proxy()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(20))
            .redirect(Policy::none())
            .dns_resolver(Arc::new(resolver))
            .build()
            .map_err(|e| {
                MonarrError::Network(format!("failed to build horizon HTTP client: {e}"))
            })?;
        Ok(Self {
            client,
            user_agent,
            max_body_bytes: max_body_bytes.clamp(64 * 1024, 16 * 1024 * 1024),
            buckets: Arc::new(Mutex::new(HashMap::new())),
            breakers: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    pub fn reqwest_client(&self) -> &reqwest::Client {
        &self.client
    }

    fn bucket_for(&self, source: &str) -> TokenBucket {
        let mut map = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
        map.entry(source.to_string())
            .or_insert_with(|| {
                // Polite rate limit: TVMaze allows 20 req / 10s; HTML sites kept to <= 20 req / min
                if source == "tvmaze" {
                    TokenBucket::new(60, 4)
                } else {
                    TokenBucket::new(20, 2)
                }
            })
            .clone()
    }

    pub fn breaker_for(&self, source: &str) -> CircuitBreaker {
        let mut map = self.breakers.lock().unwrap_or_else(|e| e.into_inner());
        map.entry(source.to_string())
            .or_insert_with(|| CircuitBreaker::new(3, 120, 3600))
            .clone()
    }

    pub async fn get_text(
        &self,
        source: &str,
        url: &str,
        db: Option<&Database>,
        use_conditional: bool,
    ) -> Result<FetchOutcome> {
        self.get_text_with_policy_and_auth(
            source,
            url,
            None,
            db,
            use_conditional,
            IpScopePolicy::PublicOnly,
        )
        .await
    }

    pub async fn get_text_with_bearer(
        &self,
        source: &str,
        url: &str,
        bearer: &str,
        db: Option<&Database>,
        use_conditional: bool,
    ) -> Result<FetchOutcome> {
        self.get_text_with_policy_and_auth(
            source,
            url,
            Some(bearer),
            db,
            use_conditional,
            IpScopePolicy::PublicOnly,
        )
        .await
    }

    #[cfg(test)]
    pub(crate) async fn get_text_with_policy_and_bearer_for_test(
        &self,
        source: &str,
        url: &str,
        bearer: Option<&str>,
        db: Option<&Database>,
        use_conditional: bool,
        policy: IpScopePolicy,
    ) -> Result<FetchOutcome> {
        self.get_text_with_policy_and_auth(source, url, bearer, db, use_conditional, policy)
            .await
    }

    #[cfg(test)]
    async fn get_text_with_policy(
        &self,
        source: &str,
        url: &str,
        db: Option<&Database>,
        use_conditional: bool,
        policy: IpScopePolicy,
    ) -> Result<FetchOutcome> {
        self.get_text_with_policy_and_auth(source, url, None, db, use_conditional, policy)
            .await
    }

    async fn get_text_with_policy_and_auth(
        &self,
        source: &str,
        url: &str,
        bearer: Option<&str>,
        db: Option<&Database>,
        use_conditional: bool,
        policy: IpScopePolicy,
    ) -> Result<FetchOutcome> {
        let initial_url = validate_http_url_with_policy(url, policy)?;
        let breaker = self.breaker_for(source);
        if let Err(until) = breaker.check_ready() {
            return Err(MonarrError::Network(format!(
                "source '{source}' circuit open until {until}"
            )));
        }

        self.bucket_for(source).acquire().await;

        let (cond_etag, cond_lm) = if use_conditional {
            if let Some(database) = db {
                if let Ok(Some(st)) = database.horizon_get_source_state(source).await {
                    (st.etag, st.last_modified)
                } else {
                    (None, None)
                }
            } else {
                (None, None)
            }
        } else {
            (None, None)
        };

        let initial_origin = origin_key(&initial_url);
        let mut current_url = initial_url;
        let mut final_resp = None;
        for hop in 0..=MAX_HORIZON_REDIRECT_HOPS {
            let same_origin = origin_key(&current_url) == initial_origin;
            let mut req = self
                .client
                .get(current_url.as_str())
                .header(USER_AGENT, &self.user_agent);
            if same_origin {
                if let Some(tok) = bearer {
                    req = req.bearer_auth(tok);
                }
                if let Some(ref etag) = cond_etag {
                    req = req.header(IF_NONE_MATCH, etag);
                }
                if let Some(ref lm) = cond_lm {
                    req = req.header(IF_MODIFIED_SINCE, lm);
                }
            }

            let resp = match req.send().await {
                Ok(r) => r,
                Err(e) => {
                    let msg = format!("{source} request failed: {}", redact_error(&e));
                    breaker.record_failure(&msg);
                    return Err(MonarrError::Network(msg));
                }
            };

            // A 304 completes a conditional fetch. It has no redirect target.
            if resp.status() == reqwest::StatusCode::NOT_MODIFIED {
                breaker.record_success();
                return Ok(FetchOutcome::NotModified);
            }
            if resp.status().is_redirection() {
                if hop >= MAX_HORIZON_REDIRECT_HOPS {
                    let msg = format!(
                        "{source} exceeded max redirects ({MAX_HORIZON_REDIRECT_HOPS}) for {}",
                        redact_url_secrets(current_url.as_str())
                    );
                    breaker.record_failure(&msg);
                    return Err(MonarrError::Network(msg));
                }
                let Some(loc) = resp.headers().get(LOCATION).and_then(|v| v.to_str().ok()) else {
                    let msg = format!(
                        "{source} HTTP {} redirect missing Location header",
                        resp.status()
                    );
                    breaker.record_failure(&msg);
                    return Err(MonarrError::Network(msg));
                };
                let joined = current_url.join(loc.trim()).map_err(|e| {
                    let msg = format!("{source} invalid redirect Location: {e}");
                    breaker.record_failure(&msg);
                    MonarrError::Policy(msg)
                })?;
                current_url =
                    validate_http_url_with_policy(joined.as_str(), policy).inspect_err(|e| {
                        breaker.record_failure(e.to_string());
                    })?;
                continue;
            }

            final_resp = Some(resp);
            break;
        }

        let resp = final_resp.ok_or_else(|| {
            let msg = format!("{source} redirect loop terminated unexpectedly");
            breaker.record_failure(&msg);
            MonarrError::Network(msg)
        })?;

        let status = resp.status();
        if !status.is_success() {
            let msg = format!(
                "{source} HTTP {status} for {}",
                redact_url_secrets(current_url.as_str())
            );
            breaker.record_failure(&msg);
            return Err(MonarrError::Network(msg));
        }

        if let Some(cl) = resp
            .headers()
            .get(CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<usize>().ok())
        {
            if cl > self.max_body_bytes {
                let msg = format!(
                    "{source} Content-Length exceeded cap ({cl} > {} bytes)",
                    self.max_body_bytes
                );
                breaker.record_failure(&msg);
                return Err(MonarrError::Network(msg));
            }
        }

        let etag = resp
            .headers()
            .get(ETAG)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let last_modified = resp
            .headers()
            .get(LAST_MODIFIED)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);

        let bytes = match read_bounded_bytes(resp, self.max_body_bytes).await {
            Ok(b) => b,
            Err(e) => {
                let msg = format!("{source} response read failed: {e}");
                breaker.record_failure(&msg);
                return Err(MonarrError::Network(msg));
            }
        };

        breaker.record_success();
        let body = String::from_utf8_lossy(&bytes).into_owned();
        Ok(FetchOutcome::Fetched {
            body,
            etag,
            last_modified,
        })
    }

    pub async fn post_json_bounded(
        &self,
        source: &str,
        url: &str,
        payload: &serde_json::Value,
        max_bytes: usize,
    ) -> Result<serde_json::Value> {
        self.post_json_bounded_with_policy(
            source,
            url,
            payload,
            max_bytes,
            IpScopePolicy::PublicOnly,
        )
        .await
    }

    #[cfg(test)]
    pub(crate) async fn post_json_bounded_with_policy_for_test(
        &self,
        source: &str,
        url: &str,
        payload: &serde_json::Value,
        max_bytes: usize,
        policy: IpScopePolicy,
    ) -> Result<serde_json::Value> {
        self.post_json_bounded_with_policy(source, url, payload, max_bytes, policy)
            .await
    }

    async fn post_json_bounded_with_policy(
        &self,
        source: &str,
        url: &str,
        payload: &serde_json::Value,
        max_bytes: usize,
        policy: IpScopePolicy,
    ) -> Result<serde_json::Value> {
        let validated = validate_http_url_with_policy(url, policy)?;
        let breaker = self.breaker_for(source);
        if let Err(until) = breaker.check_ready() {
            return Err(MonarrError::Network(format!(
                "source '{source}' circuit open until {until}"
            )));
        }
        self.bucket_for(source).acquire().await;
        let resp = match self
            .client
            .post(validated)
            .header(USER_AGENT, &self.user_agent)
            .json(payload)
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => {
                let msg = format!("{source} POST failed: {}", redact_error(&e));
                breaker.record_failure(&msg);
                return Err(MonarrError::Network(msg));
            }
        };
        let status = resp.status();
        if !status.is_success() {
            let msg = format!("{source} HTTP {status}");
            breaker.record_failure(&msg);
            return Err(MonarrError::Network(msg));
        }
        let val = match monarr_kernel::http::read_bounded_json::<serde_json::Value>(
            resp,
            max_bytes.min(self.max_body_bytes),
        )
        .await
        {
            Ok(v) => v,
            Err(e) => {
                let msg = format!("{source} JSON decode failed: {e}");
                breaker.record_failure(&msg);
                return Err(MonarrError::Network(msg));
            }
        };
        breaker.record_success();
        Ok(val)
    }

    pub async fn record_source_result(
        &self,
        db: &Database,
        source: &str,
        etag: Option<String>,
        last_modified: Option<String>,
        item_count: Option<u32>,
        err: Option<&str>,
    ) {
        let now = chrono::Utc::now();
        let prev = db.horizon_get_source_state(source).await.ok().flatten();
        let prev_failures = prev.as_ref().map(|p| p.consecutive_failures).unwrap_or(0);
        let consecutive_failures = if err.is_some() { prev_failures + 1 } else { 0 };
        let last_item_count =
            item_count.unwrap_or_else(|| prev.as_ref().map(|p| p.last_item_count).unwrap_or(0));
        let last_success_at = if err.is_none() {
            Some(now)
        } else {
            prev.as_ref().and_then(|p| p.last_success_at)
        };
        let row = HorizonSourceStateRow {
            source: source.to_string(),
            etag: etag.or_else(|| prev.as_ref().and_then(|p| p.etag.clone())),
            last_modified: last_modified
                .or_else(|| prev.as_ref().and_then(|p| p.last_modified.clone())),
            last_sync_at: Some(now),
            last_success_at,
            last_item_count,
            consecutive_failures,
            last_error: err.map(str::to_string),
        };
        let _ = db.horizon_record_source_state(&row).await;
    }
}

fn re_html_entity() -> &'static regex::Regex {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| regex::Regex::new(r"&#(x?[0-9a-fA-F]+);").expect("valid entity regex"))
}

fn re_html_tag() -> &'static regex::Regex {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| regex::Regex::new(r"<[^>]+>").expect("valid tag regex"))
}

pub fn decode_html_entities(s: &str) -> String {
    let mut out = s
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&#039;", "'")
        .replace("&apos;", "'")
        .replace("&nbsp;", " ")
        .replace("&ndash;", "-")
        .replace("&mdash;", "-");
    // Decode common numeric entities like &#8217; or &#x27;
    out = re_html_entity()
        .replace_all(&out, |caps: &regex::Captures<'_>| {
            let raw = &caps[1];
            let code = if let Some(hex_s) = raw.strip_prefix('x').or_else(|| raw.strip_prefix('X'))
            {
                u32::from_str_radix(hex_s, 16).ok()
            } else {
                raw.parse::<u32>().ok()
            };
            code.and_then(char::from_u32)
                .map(|c| c.to_string())
                .unwrap_or_else(|| caps[0].to_string())
        })
        .into_owned();
    out
}

pub fn strip_html_tags(s: &str) -> String {
    let no_tags = re_html_tag().replace_all(s, " ");
    let decoded = decode_html_entities(&no_tags);
    decoded.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{header, StatusCode};
    use axum::response::Response;
    use axum::routing::get;
    use axum::Router;

    #[tokio::test]
    async fn polite_http_client_blocks_private_and_metadata_ssrf() {
        let client = PoliteHttpClient::new("MonarrTest/0.1".into(), 64 * 1024).unwrap();
        for bad in [
            "http://127.0.0.1:8080/secret",
            "http://169.254.169.254/latest/meta-data/",
            "http://10.0.0.1/internal",
            "http://[::1]:8080/secret",
            "file:///etc/passwd",
        ] {
            let err = client
                .get_text("test_ssrf", bad, None, false)
                .await
                .unwrap_err();
            assert!(
                matches!(err, MonarrError::Policy(_)),
                "expected SSRF Policy rejection for {bad}, got {err:?}"
            );
        }
    }

    #[tokio::test]
    async fn polite_http_client_handles_unchanged_feeds_body_cap_and_unsafe_redirect() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // Raw chunked HTTP/1.1 server (no Content-Length) that streams 256 KiB in 8 KiB chunks.
        let chunk_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let chunk_addr = chunk_listener.local_addr().unwrap();
        let chunk_srv = tokio::spawn(async move {
            if let Ok((mut sock, _)) = chunk_listener.accept().await {
                let mut req_buf = [0u8; 1024];
                let _ = sock.read(&mut req_buf).await;
                let _ = sock
                    .write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n")
                    .await;
                let chunk_data = vec![b'X'; 8 * 1024];
                let chunk_hdr = format!("{:x}\r\n", chunk_data.len());
                for _ in 0..32 {
                    if sock.write_all(chunk_hdr.as_bytes()).await.is_err()
                        || sock.write_all(&chunk_data).await.is_err()
                        || sock.write_all(b"\r\n").await.is_err()
                    {
                        break;
                    }
                }
                let _ = sock.write_all(b"0\r\n\r\n").await;
            }
        });

        let app = Router::new()
            .route(
                "/unchanged",
                get(|headers: axum::http::HeaderMap| async move {
                    let etag = headers
                        .get(header::IF_NONE_MATCH)
                        .and_then(|v| v.to_str().ok());
                    if etag == Some("\"weekly\"") {
                        StatusCode::NOT_MODIFIED
                    } else {
                        StatusCode::OK
                    }
                }),
            )
            .route(
                "/redir-meta",
                get(|| async {
                    Response::builder()
                        .status(StatusCode::FOUND)
                        .header(header::LOCATION, "http://169.254.169.254/latest/meta-data/")
                        .body(Body::empty())
                        .unwrap()
                }),
            )
            .route("/ok", get(|| async { "hello &amp; &#x27;world&#x27;" }));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = PoliteHttpClient::new_with_policy(
            "MonarrTest/0.1".into(),
            64 * 1024,
            IpScopePolicy::AllowPrivateButBlockMetadata,
        )
        .unwrap();

        // Oversized chunked response rejected via streaming byte cap.
        let err_big = client
            .get_text_with_policy(
                "src_big",
                &format!("http://{chunk_addr}/oversized-chunked"),
                None,
                false,
                IpScopePolicy::AllowPrivateButBlockMetadata,
            )
            .await
            .unwrap_err();
        assert!(
            err_big.to_string().contains("exceed") || err_big.to_string().contains("cap"),
            "expected cap error, got {err_big}"
        );

        // Redirect to cloud metadata blocked fail-closed.
        let err_redir = client
            .get_text_with_policy(
                "src_redir",
                &format!("http://{addr}/redir-meta"),
                None,
                false,
                IpScopePolicy::AllowPrivateButBlockMetadata,
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err_redir, MonarrError::Policy(_)),
            "expected Policy error on metadata redirect, got {err_redir:?}"
        );

        // Repeated unchanged responses must never trip the source circuit breaker.
        let db = Database::open_in_memory().unwrap();
        client
            .record_source_result(
                &db,
                "tvmaze",
                Some("\"weekly\"".into()),
                None,
                Some(7),
                None,
            )
            .await;
        for _ in 0..4 {
            let response = client
                .get_text_with_policy(
                    "tvmaze",
                    &format!("http://{addr}/unchanged"),
                    Some(&db),
                    true,
                    IpScopePolicy::AllowPrivateButBlockMetadata,
                )
                .await
                .unwrap();
            assert!(matches!(response, FetchOutcome::NotModified));
        }

        // Normal body succeeds and OnceLock entity/tag stripping works.
        let ok = client
            .get_text_with_policy(
                "src_ok",
                &format!("http://{addr}/ok"),
                None,
                false,
                IpScopePolicy::AllowPrivateButBlockMetadata,
            )
            .await
            .unwrap();
        match ok {
            FetchOutcome::Fetched { body, .. } => {
                assert_eq!(decode_html_entities(&body), "hello & 'world'");
                assert_eq!(
                    strip_html_tags(&format!("<b>{body}</b>")),
                    "hello & 'world'"
                );
            }
            FetchOutcome::NotModified => panic!("expected Fetched"),
        }

        chunk_srv.abort();
        srv.abort();
    }
}
