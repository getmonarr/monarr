use monarr_core::{MonarrError, Result};
use monarr_db::horizon::HorizonSourceStateRow;
use monarr_db::Database;
use monarr_kernel::{CircuitBreaker, TokenBucket};
use reqwest::header::{ETAG, IF_MODIFIED_SINCE, IF_NONE_MATCH, LAST_MODIFIED, USER_AGENT};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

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
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(20))
            .redirect(reqwest::redirect::Policy::limited(5))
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
        let breaker = self.breaker_for(source);
        if let Err(until) = breaker.check_ready() {
            return Err(MonarrError::Network(format!(
                "source '{source}' circuit open until {until}"
            )));
        }

        self.bucket_for(source).acquire().await;

        let mut req = self.client.get(url).header(USER_AGENT, &self.user_agent);
        if use_conditional {
            if let Some(database) = db {
                if let Ok(Some(st)) = database.horizon_get_source_state(source).await {
                    if let Some(ref etag) = st.etag {
                        req = req.header(IF_NONE_MATCH, etag);
                    }
                    if let Some(ref lm) = st.last_modified {
                        req = req.header(IF_MODIFIED_SINCE, lm);
                    }
                }
            }
        }

        let resp = match req.send().await {
            Ok(r) => r,
            Err(e) => {
                breaker.record_failure(e.to_string());
                return Err(MonarrError::Network(format!(
                    "{source} request failed: {e}"
                )));
            }
        };

        let status = resp.status();
        if status == reqwest::StatusCode::NOT_MODIFIED {
            breaker.record_success();
            return Ok(FetchOutcome::NotModified);
        }
        if !status.is_success() {
            let msg = format!("{source} HTTP {status} for {url}");
            breaker.record_failure(&msg);
            return Err(MonarrError::Network(msg));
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

        let bytes = match resp.bytes().await {
            Ok(b) => b,
            Err(e) => {
                breaker.record_failure(e.to_string());
                return Err(MonarrError::Network(format!(
                    "{source} body read failed: {e}"
                )));
            }
        };
        if bytes.len() > self.max_body_bytes {
            let msg = format!(
                "{source} response exceeded cap ({} > {} bytes)",
                bytes.len(),
                self.max_body_bytes
            );
            breaker.record_failure(&msg);
            return Err(MonarrError::Network(msg));
        }

        breaker.record_success();
        let body = String::from_utf8_lossy(&bytes).into_owned();
        Ok(FetchOutcome::Fetched {
            body,
            etag,
            last_modified,
        })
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
    let re = regex::Regex::new(r"&#(x?[0-9a-fA-F]+);").expect("valid entity regex");
    out = re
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
    let re = regex::Regex::new(r"<[^>]+>").expect("valid tag regex");
    let no_tags = re.replace_all(s, " ");
    let decoded = decode_html_entities(&no_tags);
    decoded.split_whitespace().collect::<Vec<_>>().join(" ")
}
