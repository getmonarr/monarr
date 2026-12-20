use monarr_core::{MonarrError, Result};
use monarr_kernel::admission::{AdmissionKind, OperationLease, OperationResources};
use monarr_kernel::http::{
    redact_error, send_with_ssrf_redirects_with_policy, validate_http_url, HttpClientPool,
    IpScopePolicy,
};
use monarr_kernel::SharedAdmissionController;
use reqwest::header::{ACCEPT, AUTHORIZATION, ETAG, IF_NONE_MATCH, USER_AGENT};
use reqwest::Client;
use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::Arc;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

pub const MAX_TREE_BODY_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_JSON_BODY_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_TRASH_FETCH_CONCURRENCY: usize = 4;
pub const MAX_TREE_ENTRIES: usize = 5000;

fn is_valid_github_repo_slug(repo: &str) -> bool {
    let mut parts = repo.split('/');
    let Some(owner) = parts.next() else {
        return false;
    };
    let Some(name) = parts.next() else {
        return false;
    };
    if parts.next().is_some() {
        return false;
    }
    let valid_part = |p: &str| {
        !p.is_empty()
            && p != "."
            && p != ".."
            && p.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    };
    valid_part(owner) && valid_part(name)
}

fn is_github_token_origin(url: &reqwest::Url, expected_host: &str) -> bool {
    url.scheme() == "https"
        && url.port().is_none_or(|p| p == 443)
        && url
            .host_str()
            .is_some_and(|h| h.eq_ignore_ascii_case(expected_host))
}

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

/// Bounded TRaSH Guides HTTP client using the shared `HttpClientPool`
/// and `SharedAdmissionController` (`AdmissionKind::PolicySync`).
#[derive(Clone)]
pub struct TrashGuidesClient {
    http_pool: HttpClientPool,
    override_client: Option<Client>,
    upstream_base_url: Option<String>,
    admission: SharedAdmissionController,
    local_fetch_sem: Arc<Semaphore>,
    local_concurrency: usize,
}

fn trash_local_concurrency(admission: &SharedAdmissionController) -> usize {
    if admission.memory_budget().constrained_256m {
        2
    } else {
        MAX_TRASH_FETCH_CONCURRENCY
    }
}

impl TrashGuidesClient {
    pub fn new(http_pool: HttpClientPool) -> Self {
        let admission = SharedAdmissionController::shared();
        let local_concurrency = trash_local_concurrency(&admission);
        Self {
            http_pool,
            override_client: None,
            upstream_base_url: None,
            admission,
            local_fetch_sem: Arc::new(Semaphore::new(local_concurrency)),
            local_concurrency,
        }
    }

    pub fn with_admission(mut self, admission: SharedAdmissionController) -> Self {
        let local_concurrency = trash_local_concurrency(&admission);
        self.admission = admission;
        self.local_concurrency = local_concurrency;
        self.local_fetch_sem = Arc::new(Semaphore::new(local_concurrency));
        self
    }

    pub fn admission(&self) -> &SharedAdmissionController {
        &self.admission
    }

    async fn acquire_policy_lease(&self, memory_bytes: u64) -> Result<OperationLease> {
        self.admission
            .acquire_operation(
                OperationResources::new(AdmissionKind::PolicySync).with_memory_bytes(memory_bytes),
            )
            .await
    }

    pub fn with_http_client(mut self, client: Client) -> Self {
        self.override_client = Some(client);
        self
    }

    pub fn with_upstream_base_url(mut self, base: Option<String>) -> Self {
        self.upstream_base_url = base;
        self
    }

    fn allow_private(&self) -> bool {
        self.upstream_base_url.is_some()
    }

    async fn send_get<F>(
        &self,
        url: &reqwest::Url,
        allow_priv: bool,
        configure: F,
    ) -> Result<reqwest::Response>
    where
        F: Fn(reqwest::RequestBuilder, bool) -> reqwest::RequestBuilder,
    {
        if let Some(ref client) = self.override_client {
            return configure(client.get(url.clone()), true)
                .send()
                .await
                .map_err(|e| {
                    MonarrError::Network(format!("TRaSH fetch failed: {}", redact_error(&e)))
                });
        }
        let policy = if allow_priv {
            IpScopePolicy::AllowPrivateButBlockMetadata
        } else {
            IpScopePolicy::PublicOnly
        };
        send_with_ssrf_redirects_with_policy(
            &self.http_pool,
            Method::GET,
            url.as_str(),
            policy,
            false,
            5,
            configure,
        )
        .await
    }

    pub async fn fetch_tree(
        &self,
        repo: &str,
        branch: &str,
        prev_etag: Option<&str>,
        github_token: Option<&str>,
        force_refresh: bool,
    ) -> Result<TrashTreeResponse> {
        let _lease = self
            .acquire_policy_lease(MAX_TREE_BODY_BYTES as u64)
            .await?;
        let clean_repo = repo.trim().trim_matches('/');
        let clean_branch = branch.trim();
        let url = if let Some(ref base) = self.upstream_base_url {
            format!(
                "{}/git/trees/{clean_branch}?recursive=1",
                base.trim_end_matches('/')
            )
        } else {
            if !is_valid_github_repo_slug(clean_repo) {
                return Err(MonarrError::Policy(format!(
                    "invalid TRaSH source_repo slug '{clean_repo}'; expected 'owner/repo'"
                )));
            }
            format!(
                "https://api.github.com/repos/{clean_repo}/git/trees/{clean_branch}?recursive=1"
            )
        };

        let allow_priv = self.allow_private();
        let parsed = validate_http_url(&url, allow_priv)?;
        let attach_token = github_token
            .filter(|s| !s.trim().is_empty())
            .filter(|_| !allow_priv && is_github_token_origin(&parsed, "api.github.com"))
            .map(|s| s.trim().to_string());
        let send_etag = if !force_refresh {
            prev_etag
                .filter(|s| !s.trim().is_empty())
                .map(|s| s.trim().to_string())
        } else {
            None
        };

        let resp = self
            .send_get(&parsed, allow_priv, |mut req, same_origin| {
                req = req
                    .header(ACCEPT, "application/vnd.github+json")
                    .header(USER_AGENT, "monarr-recyclarr/1.0");
                if same_origin {
                    if let Some(ref token) = attach_token {
                        req = req.header(AUTHORIZATION, format!("Bearer {token}"));
                    }
                    if let Some(ref etag) = send_etag {
                        req = req.header(IF_NONE_MATCH, etag);
                    }
                }
                req
            })
            .await
            .map_err(|e| MonarrError::Network(format!("TRaSH tree fetch failed: {e}")))?;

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

        if val.get("truncated").and_then(Value::as_bool) == Some(true) {
            return Err(MonarrError::Policy(
                "TRaSH Git tree response was truncated by upstream API".into(),
            ));
        }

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
                if entries.len() >= MAX_TREE_ENTRIES {
                    return Err(MonarrError::Policy(format!(
                        "TRaSH Git tree exceeded MAX_TREE_ENTRIES ({MAX_TREE_ENTRIES})"
                    )));
                }
                entries.push(TrashTreeEntry {
                    path: path.to_string(),
                    sha: sha.to_string(),
                    size,
                });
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
        let _lease = self
            .acquire_policy_lease(MAX_JSON_BODY_BYTES as u64)
            .await?;
        self.fetch_raw_json_admitted(repo, tree_sha_or_branch, path, github_token)
            .await
    }

    async fn fetch_raw_json_admitted(
        &self,
        repo: &str,
        tree_sha_or_branch: &str,
        path: &str,
        github_token: Option<&str>,
    ) -> Result<Value> {
        let _local_permit = self
            .local_fetch_sem
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| MonarrError::Internal("TRaSH fetch semaphore closed".into()))?;
        let clean_repo = repo.trim().trim_matches('/');
        let clean_ref = tree_sha_or_branch.trim();
        let clean_path = path.trim().trim_start_matches('/');
        let url = if let Some(ref base) = self.upstream_base_url {
            format!("{}/{clean_path}", base.trim_end_matches('/'))
        } else {
            if !is_valid_github_repo_slug(clean_repo) {
                return Err(MonarrError::Policy(format!(
                    "invalid TRaSH source_repo slug '{clean_repo}'; expected 'owner/repo'"
                )));
            }
            format!("https://raw.githubusercontent.com/{clean_repo}/{clean_ref}/{clean_path}")
        };

        let allow_priv = self.allow_private();
        let parsed = validate_http_url(&url, allow_priv)?;
        let attach_token = github_token
            .filter(|s| !s.trim().is_empty())
            .filter(|_| !allow_priv && is_github_token_origin(&parsed, "raw.githubusercontent.com"))
            .map(|s| s.trim().to_string());

        let resp = self
            .send_get(&parsed, allow_priv, |mut req, same_origin| {
                req = req.header(USER_AGENT, "monarr-recyclarr/1.0");
                if same_origin {
                    if let Some(ref token) = attach_token {
                        req = req.header(AUTHORIZATION, format!("Bearer {token}"));
                    }
                }
                req
            })
            .await
            .map_err(|e| {
                MonarrError::Network(format!("TRaSH blob fetch failed ({clean_path}): {e}"))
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
        let _lease = self
            .acquire_policy_lease(MAX_JSON_BODY_BYTES as u64)
            .await?;
        let val = self
            .fetch_raw_json_admitted(repo, tree_sha_or_branch, "metadata.json", github_token)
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
        let batch_mem = (self.local_concurrency as u64).saturating_mul(MAX_JSON_BODY_BYTES as u64);
        let _lease = self.acquire_policy_lease(batch_mem).await?;
        let mut set = JoinSet::new();
        for path in paths {
            let client = self.clone();
            let repo = repo.to_string();
            let ref_s = tree_sha_or_branch.to_string();
            let path = path.clone();
            let token = github_token.map(ToOwned::to_owned);
            set.spawn(async move {
                let val = client
                    .fetch_raw_json_admitted(&repo, &ref_s, &path, token.as_deref())
                    .await?;
                Ok::<(String, Value), MonarrError>((path, val))
            });
        }
        let mut out = Vec::with_capacity(paths.len());
        while let Some(joined) = set.join_next().await {
            let res = joined
                .map_err(|e| MonarrError::Internal(format!("TRaSH fetch task join failed: {e}")))?;
            match res {
                Ok(pair) => out.push(pair),
                Err(err) => {
                    set.shutdown().await;
                    return Err(err);
                }
            }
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

#[cfg(test)]
mod tests {
    use super::*;
    use monarr_kernel::{ContainerMemoryBudget, MIB};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn spawn_mock_trash_server() -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let active_c = Arc::clone(&active);
        let peak_c = Arc::clone(&peak);
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let active_c = Arc::clone(&active_c);
                let peak_c = Arc::clone(&peak_c);
                tokio::spawn(async move {
                    let cur = active_c.fetch_add(1, Ordering::SeqCst) + 1;
                    peak_c.fetch_max(cur, Ordering::SeqCst);

                    let mut buf = [0u8; 2048];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let target = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");

                    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                    let body = if target.starts_with("/git/trees/") {
                        r#"{"sha":"deadbeef","tree":[{"type":"blob","path":"metadata.json","sha":"m1","size":30},{"type":"blob","path":"docs/json/radarr/cf/a.json","sha":"a1","size":15},{"type":"blob","path":"docs/json/radarr/cf/b.json","sha":"b1","size":15},{"type":"blob","path":"docs/json/radarr/cf/c.json","sha":"c1","size":15},{"type":"blob","path":"docs/json/radarr/cf/d.json","sha":"d1","size":15}]}"#.to_string()
                    } else if target == "/metadata.json" {
                        r#"{"json_paths":{"radarr":{"custom_formats":["docs/json/radarr/cf"]},"sonarr":{}}}"#
                            .to_string()
                    } else {
                        format!(r#"{{"path":"{target}"}}"#)
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.shutdown().await;
                    active_c.fetch_sub(1, Ordering::SeqCst);
                });
            }
        });
        (format!("http://{addr}"), peak, handle)
    }

    #[tokio::test]
    async fn w05_trash_client_single_owner_admission_and_local_concurrency_on_both_profiles() {
        for (limit, expected_local_cap) in [(256 * MIB, 2usize), (2048 * MIB, 4usize)] {
            let (base_url, peak_in_flight, server) = spawn_mock_trash_server().await;
            let budget = ContainerMemoryBudget::from_cgroup_limit(Some(limit));
            let adm = SharedAdmissionController::new(&budget);
            let pool = HttpClientPool::new().unwrap();
            let client = TrashGuidesClient::new(pool)
                .with_upstream_base_url(Some(base_url))
                .with_admission(adm.clone());

            // Verify fetch_tree, fetch_metadata, and fetch_json_batch never self-deadlock on 256m (medium=1).
            let tree = client
                .fetch_tree("TRaSH-Guides/Guides", "master", None, None, true)
                .await
                .unwrap();
            assert_eq!(tree.tree_sha, "deadbeef");

            let meta = client
                .fetch_metadata("TRaSH-Guides/Guides", &tree.tree_sha, None)
                .await
                .unwrap();
            assert_eq!(meta.radarr.custom_formats, vec!["docs/json/radarr/cf"]);

            let paths = vec![
                "docs/json/radarr/cf/a.json".to_string(),
                "docs/json/radarr/cf/b.json".to_string(),
                "docs/json/radarr/cf/c.json".to_string(),
                "docs/json/radarr/cf/d.json".to_string(),
            ];
            let batch = client
                .fetch_json_batch("TRaSH-Guides/Guides", &tree.tree_sha, &paths, None)
                .await
                .unwrap();
            assert_eq!(batch.len(), 4);
            let observed_peak = peak_in_flight.load(Ordering::SeqCst);
            assert!(
                observed_peak <= expected_local_cap,
                "local HTTP fanout {observed_peak} exceeded {expected_local_cap} cap for budget {limit:?}"
            );

            // Cancel a queued batch fetch cleanly while Medium is occupied and verify release.
            let mut held = Vec::with_capacity(budget.medium_slot_permits);
            for _ in 0..budget.medium_slot_permits {
                held.push(adm.acquire_medium().await.unwrap());
            }
            let c2 = client.clone();
            let cancel_fut = tokio::spawn(async move {
                c2.fetch_json_batch("TRaSH-Guides/Guides", "deadbeef", &paths, None)
                    .await
            });
            tokio::time::timeout(std::time::Duration::from_secs(1), async {
                while adm.snapshot().medium_waiting == 0 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            cancel_fut.abort();
            let _ = cancel_fut.await;
            drop(held);

            let snap = adm.snapshot();
            assert_eq!(snap.policy_sync_available, 1);
            assert_eq!(snap.medium_available, budget.medium_slot_permits);
            assert_eq!(snap.medium_waiting, 0);
            assert_eq!(snap.reserved_memory_bytes, 0);
            assert!(snap.by_class["policy_sync"].granted >= 3);
            assert!(snap.by_class["policy_sync"].cancellations >= 1);

            server.abort();
        }
    }

    #[tokio::test]
    async fn as04_trash_client_rejects_loopback_and_arbitrary_url_repos() {
        let pool = HttpClientPool::new().unwrap();
        let client = TrashGuidesClient::new(pool);
        for bad_repo in [
            "http://127.0.0.1:8080/internal",
            "http://localhost:9000/internal",
            "https://attacker.example/org/repo",
            "../evil/repo",
            "owner/repo/extra",
        ] {
            let err = client
                .fetch_tree(bad_repo, "master", None, Some("ghp_secret"), true)
                .await
                .unwrap_err();
            assert!(
                matches!(err, MonarrError::Policy(_) | MonarrError::Network(_)),
                "expected rejection for repo '{bad_repo}', got {err:?}"
            );
            let err2 = client
                .fetch_raw_json(bad_repo, "master", "metadata.json", Some("ghp_secret"))
                .await
                .unwrap_err();
            assert!(
                matches!(err2, MonarrError::Policy(_) | MonarrError::Network(_)),
                "expected raw fetch rejection for repo '{bad_repo}', got {err2:?}"
            );
        }
    }
}
