use monarr_core::{MonarrError, Result};
use monarr_kernel::http::{redact_error, validate_http_url, HttpClientPool};
use reqwest::header::{ACCEPT, AUTHORIZATION, ETAG, IF_NONE_MATCH, USER_AGENT};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::Arc;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

pub const MAX_TREE_BODY_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_JSON_BODY_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_TRASH_FETCH_CONCURRENCY: usize = 4;
pub const MAX_TREE_ENTRIES: usize = 1500;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TrashTreeEntry {
    pub path: String,
    pub sha: String,
    pub size: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TrashTreeResponse {
    pub tree_sha: String,
    pub etag: Option<String>,
    pub not_modified: bool,
    pub entries: Vec<TrashTreeEntry>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct TrashDomainPaths {
    pub custom_formats: Vec<String>,
    pub qualities: Vec<String>,
    pub naming: Vec<String>,
    pub cf_groups: Vec<String>,
    pub quality_profiles: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct TrashMetadata {
    pub radarr: TrashDomainPaths,
    pub sonarr: TrashDomainPaths,
}

impl TrashMetadata {
    pub fn from_json_value(val: &Value) -> Result<Self> {
        let jp = val.get("json_paths").ok_or_else(|| {
            MonarrError::Parse("TRaSH metadata.json missing 'json_paths' object".into())
        })?;
        let radarr = parse_domain_paths(jp.get("radarr"));
        let sonarr = parse_domain_paths(jp.get("sonarr"));
        Ok(Self { radarr, sonarr })
    }

    pub fn for_kind(&self, is_movie: bool) -> &TrashDomainPaths {
        if is_movie {
            &self.radarr
        } else {
            &self.sonarr
        }
    }
}

fn parse_domain_paths(val: Option<&Value>) -> TrashDomainPaths {
    let Some(obj) = val.and_then(Value::as_object) else {
        return TrashDomainPaths::default();
    };
    let read_list = |k: &str| -> Vec<String> {
        obj.get(k)
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(|s| s.trim().trim_matches('/').to_string())
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default()
    };
    TrashDomainPaths {
        custom_formats: read_list("custom_formats"),
        qualities: read_list("qualities"),
        naming: read_list("naming"),
        cf_groups: read_list("cf_groups"),
        quality_profiles: read_list("quality_profiles"),
    }
}

/// Bounded TRaSH Guides HTTP client using the shared `HttpClientPool`.
#[derive(Clone)]
pub struct TrashGuidesClient {
    http_pool: HttpClientPool,
    override_client: Option<Client>,
    upstream_base_url: Option<String>,
}

impl TrashGuidesClient {
    pub fn new(http_pool: HttpClientPool) -> Self {
        Self {
            http_pool,
            override_client: None,
            upstream_base_url: None,
        }
    }

    pub fn with_http_client(mut self, client: Client) -> Self {
        self.override_client = Some(client);
        self
    }

    pub fn with_upstream_base_url(mut self, base: Option<String>) -> Self {
        self.upstream_base_url = base;
        self
    }

    fn client(&self) -> &Client {
        self.override_client
            .as_ref()
            .unwrap_or_else(|| self.http_pool.standard())
    }

    fn allow_private(&self) -> bool {
        self.upstream_base_url.is_some()
    }

    pub async fn fetch_tree(
        &self,
        repo: &str,
        branch: &str,
        prev_etag: Option<&str>,
        github_token: Option<&str>,
        force_refresh: bool,
    ) -> Result<TrashTreeResponse> {
        let clean_repo = repo.trim().trim_matches('/');
        let clean_branch = branch.trim();
        let url = if let Some(ref base) = self.upstream_base_url {
            format!(
                "{}/git/trees/{clean_branch}?recursive=1",
                base.trim_end_matches('/')
            )
        } else if clean_repo.starts_with("http://") || clean_repo.starts_with("https://") {
            format!(
                "{}/git/trees/{clean_branch}?recursive=1",
                clean_repo.trim_end_matches('/')
            )
        } else {
            format!(
                "https://api.github.com/repos/{clean_repo}/git/trees/{clean_branch}?recursive=1"
            )
        };

        let allow_priv = self.allow_private()
            || clean_repo.starts_with("http://127.0.0.1")
            || clean_repo.starts_with("http://localhost");
        let parsed = validate_http_url(&url, allow_priv)?;

        let mut req = self
            .client()
            .get(parsed)
            .header(ACCEPT, "application/vnd.github+json")
            .header(USER_AGENT, "monarr-recyclarr/1.0");
        if let Some(token) = github_token.filter(|s| !s.trim().is_empty()) {
            req = req.header(AUTHORIZATION, format!("Bearer {}", token.trim()));
        }
        if !force_refresh {
            if let Some(etag) = prev_etag.filter(|s| !s.trim().is_empty()) {
                req = req.header(IF_NONE_MATCH, etag.trim());
            }
        }

        let resp = req.send().await.map_err(|e| {
            MonarrError::Network(format!("TRaSH tree fetch failed: {}", redact_error(&e)))
        })?;

        let etag = resp
            .headers()
            .get(ETAG)
            .and_then(|v| v.to_str().ok())
            .map(ToOwned::to_owned);

        if resp.status() == reqwest::StatusCode::NOT_MODIFIED {
            return Ok(TrashTreeResponse {
                tree_sha: String::new(),
                etag: etag.or_else(|| prev_etag.map(ToOwned::to_owned)),
                not_modified: true,
                entries: Vec::new(),
            });
        }

        if resp.status() == reqwest::StatusCode::TOO_MANY_REQUESTS
            || (resp.status() == reqwest::StatusCode::FORBIDDEN
                && resp
                    .headers()
                    .get("x-ratelimit-remaining")
                    .and_then(|v| v.to_str().ok())
                    == Some("0"))
        {
            let reset_secs = resp
                .headers()
                .get("x-ratelimit-reset")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.parse::<i64>().ok())
                .map(|ts| (ts - chrono::Utc::now().timestamp()).max(1) as u64)
                .unwrap_or(60);
            return Err(MonarrError::RateLimited {
                retry_after_ms: reset_secs.saturating_mul(1000),
            });
        }

        if !resp.status().is_success() {
            return Err(MonarrError::Network(format!(
                "TRaSH tree fetch returned HTTP {}",
                resp.status()
            )));
        }

        let bytes = read_bounded_bytes(resp, MAX_TREE_BODY_BYTES, "TRaSH Git tree").await?;
        let val: Value = serde_json::from_slice(&bytes)
            .map_err(|e| MonarrError::Parse(format!("invalid TRaSH tree JSON: {e}")))?;

        let tree_sha = val
            .get("sha")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();

        let mut entries = Vec::new();
        if let Some(arr) = val.get("tree").and_then(Value::as_array) {
            for item in arr {
                let is_blob = item
                    .get("type")
                    .and_then(Value::as_str)
                    .is_none_or(|t| t == "blob");
                if !is_blob {
                    continue;
                }
                let Some(path) = item.get("path").and_then(Value::as_str) else {
                    continue;
                };
                if !(path == "metadata.json"
                    || path.starts_with("docs/json/")
                    || path.starts_with("includes/"))
                {
                    continue;
                }
                let Some(sha) = item.get("sha").and_then(Value::as_str) else {
                    continue;
                };
                let size = item.get("size").and_then(Value::as_u64);
                entries.push(TrashTreeEntry {
                    path: path.to_string(),
                    sha: sha.to_string(),
                    size,
                });
                if entries.len() >= MAX_TREE_ENTRIES {
                    break;
                }
            }
        }

        Ok(TrashTreeResponse {
            tree_sha,
            etag,
            not_modified: false,
            entries,
        })
    }

    pub async fn fetch_raw_json(
        &self,
        repo: &str,
        tree_sha_or_branch: &str,
        path: &str,
        github_token: Option<&str>,
    ) -> Result<Value> {
        let clean_repo = repo.trim().trim_matches('/');
        let clean_ref = tree_sha_or_branch.trim();
        let clean_path = path.trim().trim_start_matches('/');
        let url = if let Some(ref base) = self.upstream_base_url {
            format!("{}/{clean_path}", base.trim_end_matches('/'))
        } else if clean_repo.starts_with("http://") || clean_repo.starts_with("https://") {
            format!("{}/{clean_path}", clean_repo.trim_end_matches('/'))
        } else {
            format!("https://raw.githubusercontent.com/{clean_repo}/{clean_ref}/{clean_path}")
        };

        let allow_priv = self.allow_private()
            || clean_repo.starts_with("http://127.0.0.1")
            || clean_repo.starts_with("http://localhost");
        let parsed = validate_http_url(&url, allow_priv)?;

        let mut req = self
            .client()
            .get(parsed)
            .header(USER_AGENT, "monarr-recyclarr/1.0");
        if let Some(token) = github_token.filter(|s| !s.trim().is_empty()) {
            if self.upstream_base_url.is_none() {
                req = req.header(AUTHORIZATION, format!("Bearer {}", token.trim()));
            }
        }

        let resp = req.send().await.map_err(|e| {
            MonarrError::Network(format!(
                "TRaSH blob fetch failed ({clean_path}): {}",
                redact_error(&e)
            ))
        })?;
        if !resp.status().is_success() {
            return Err(MonarrError::Network(format!(
                "TRaSH blob '{clean_path}' returned HTTP {}",
                resp.status()
            )));
        }

        let bytes = read_bounded_bytes(resp, MAX_JSON_BODY_BYTES, clean_path).await?;
        serde_json::from_slice(&bytes)
            .map_err(|e| MonarrError::Parse(format!("invalid JSON in '{clean_path}': {e}")))
    }

    pub async fn fetch_metadata(
        &self,
        repo: &str,
        tree_sha_or_branch: &str,
        github_token: Option<&str>,
    ) -> Result<TrashMetadata> {
        let val = self
            .fetch_raw_json(repo, tree_sha_or_branch, "metadata.json", github_token)
            .await?;
        TrashMetadata::from_json_value(&val)
    }

    pub async fn fetch_json_batch(
        &self,
        repo: &str,
        tree_sha_or_branch: &str,
        paths: &[String],
        github_token: Option<&str>,
    ) -> Result<Vec<(String, Value)>> {
        if paths.is_empty() {
            return Ok(Vec::new());
        }
        let sem = Arc::new(Semaphore::new(MAX_TRASH_FETCH_CONCURRENCY));
        let mut set = JoinSet::new();
        for path in paths {
            let sem = Arc::clone(&sem);
            let client = self.clone();
            let repo = repo.to_string();
            let ref_s = tree_sha_or_branch.to_string();
            let path = path.clone();
            let token = github_token.map(ToOwned::to_owned);
            set.spawn(async move {
                let _permit = sem
                    .acquire_owned()
                    .await
                    .map_err(|_| MonarrError::Internal("TRaSH fetch semaphore closed".into()))?;
                let val = client
                    .fetch_raw_json(&repo, &ref_s, &path, token.as_deref())
                    .await?;
                Ok::<(String, Value), MonarrError>((path, val))
            });
        }
        let mut out = Vec::with_capacity(paths.len());
        while let Some(joined) = set.join_next().await {
            let res = joined
                .map_err(|e| MonarrError::Internal(format!("TRaSH fetch task join failed: {e}")))?;
            out.push(res?);
        }
        Ok(out)
    }
}

async fn read_bounded_bytes(
    mut resp: reqwest::Response,
    max_bytes: usize,
    label: &str,
) -> Result<Vec<u8>> {
    if let Some(len) = resp.content_length() {
        if len as usize > max_bytes {
            return Err(MonarrError::Policy(format!(
                "{label} response size {len} bytes exceeds {max_bytes} byte cap"
            )));
        }
    }
    let mut buf = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| MonarrError::Network(format!("stream read error ({label}): {e}")))?
    {
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return Err(MonarrError::Policy(format!(
                "{label} response exceeded {max_bytes} byte hard memory cap"
            )));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}
