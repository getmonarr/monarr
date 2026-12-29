use monarr_core::{MonarrError, Result, SecretString};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;
use url::Url;

pub mod aria2;
pub mod deluge;
pub mod rtorrent;
mod slskd;

const MAX_INPUT_BYTES: usize = 16 * 1024;
const MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
const MAX_INSTANCE_LEN: usize = 64;
const MAX_JOB_ID_LEN: usize = 512;
const MAX_ACCOUNT_OR_PEER_LEN: usize = 128;
const MAX_FILES: usize = 4096;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const MANIFEST_SCHEMA_VERSION: &str = "monarr.transfer_check.manifest.v1";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Target {
    provider: String,
    instance: String,
    endpoint: String,
    job_id: String,
    secret: SecretString,
    #[serde(default)]
    account: Option<String>,
    #[serde(default)]
    peer: Option<String>,
    #[serde(default)]
    expected_manifest_sha256: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Paused,
    Active,
    Queued,
    Complete,
    Failed,
    Stopped,
}

impl State {
    fn as_str(self) -> &'static str {
        match self {
            Self::Paused => "paused",
            Self::Active => "active",
            Self::Queued => "queued",
            Self::Complete => "complete",
            Self::Failed => "failed",
            Self::Stopped => "stopped",
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct Part {
    path: String,
    bytes: u64,
    selected: bool,
}

#[derive(Clone, PartialEq, Eq)]
struct Observation {
    identity: String,
    state: State,
    files: Vec<Part>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Provider {
    Deluge,
    Aria2,
    Rtorrent,
    Slskd,
}

impl Provider {
    fn parse(raw: &str) -> Result<Self> {
        match raw {
            "deluge" => Ok(Self::Deluge),
            "aria2" => Ok(Self::Aria2),
            "rtorrent" => Ok(Self::Rtorrent),
            "slskd" => Ok(Self::Slskd),
            _ => Err(held()),
        }
    }
}

/// Returns a static, sanitized error so raw protocol errors, endpoints,
/// credentials, identities, and paths are never leaked.
fn held() -> MonarrError {
    MonarrError::Policy("transfer check held".to_string())
}

/// Enforces exact HTTP 200 and a 2 MiB response body limit.
async fn body(response: reqwest::Response) -> Result<Vec<u8>> {
    if response.status() != reqwest::StatusCode::OK {
        return Err(held());
    }
    crate::read_bounded_response_bytes(response, MAX_RESPONSE_BYTES, "transfer_check")
        .await
        .map_err(|_| held())
}

/// Validates a read-only transfer target from a bounded JSON payload and
/// returns a sanitized qualification summary after two matching probes.
pub async fn inspect_json(input: &[u8]) -> Result<serde_json::Value> {
    if input.is_empty() || input.len() > MAX_INPUT_BYTES {
        return Err(held());
    }
    let target: Target = serde_json::from_slice(input).map_err(|_| held())?;
    let (provider, endpoint_url) = validate_target(&target)?;
    let http = build_http_client()?;

    let first = dispatch_inspect(provider, &http, &endpoint_url, &target).await?;
    let first_norm = normalize_observation(&first)?;

    let second = dispatch_inspect(provider, &http, &endpoint_url, &target).await?;
    let second_norm = normalize_observation(&second)?;

    verify_matching_observations(
        &target,
        &endpoint_url,
        &first,
        &first_norm,
        &second,
        &second_norm,
    )
}

fn validate_target(target: &Target) -> Result<(Provider, Url)> {
    let provider = Provider::parse(&target.provider)?;
    validate_instance_name(&target.instance)?;
    let endpoint_url = validate_endpoint_url(provider, &target.endpoint)?;
    validate_job_id(&target.job_id)?;

    if target.secret.expose_secret().is_empty() {
        return Err(held());
    }

    validate_account_and_peer(provider, target.account.as_deref(), target.peer.as_deref())?;

    if let Some(expected) = target.expected_manifest_sha256.as_deref() {
        validate_lower_sha256_hex(expected)?;
    }

    Ok((provider, endpoint_url))
}

fn validate_instance_name(instance: &str) -> Result<()> {
    if instance.is_empty()
        || instance.len() > MAX_INSTANCE_LEN
        || instance == "."
        || instance == ".."
        || !instance
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(held());
    }
    Ok(())
}

fn validate_job_id(job_id: &str) -> Result<()> {
    if job_id.is_empty()
        || job_id.len() > MAX_JOB_ID_LEN
        || job_id.trim() != job_id
        || job_id.chars().any(char::is_control)
    {
        return Err(held());
    }
    Ok(())
}

fn validate_account_and_peer(
    provider: Provider,
    account: Option<&str>,
    peer: Option<&str>,
) -> Result<()> {
    match provider {
        Provider::Deluge | Provider::Aria2 => {
            if account.is_some() || peer.is_some() {
                return Err(held());
            }
        }
        Provider::Rtorrent => {
            if peer.is_some() {
                return Err(held());
            }
            if let Some(acct) = account {
                if acct.is_empty()
                    || acct.len() > MAX_ACCOUNT_OR_PEER_LEN
                    || acct.trim() != acct
                    || acct.chars().any(char::is_control)
                    || acct.contains(':')
                {
                    return Err(held());
                }
            }
        }
        Provider::Slskd => {
            if account.is_some() {
                return Err(held());
            }
            let Some(p) = peer else {
                return Err(held());
            };
            if p.is_empty()
                || p.len() > MAX_ACCOUNT_OR_PEER_LEN
                || p.trim() != p
                || p.chars().any(char::is_control)
                || p.contains('/')
                || p.contains('\\')
                || p == "."
                || p == ".."
            {
                return Err(held());
            }
        }
    }
    Ok(())
}

fn validate_lower_sha256_hex(hex_str: &str) -> Result<()> {
    if hex_str.len() != 64
        || !hex_str
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(held());
    }
    Ok(())
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn has_unsafe_percent_encoding(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let (Some(&b1), Some(&b2)) = (bytes.get(i + 1), bytes.get(i + 2)) else {
                return true;
            };
            let (Some(hi), Some(lo)) = (hex_nibble(b1), hex_nibble(b2)) else {
                return true;
            };
            let decoded = (hi << 4) | lo;
            if decoded < 0x20
                || decoded == 0x7f
                || matches!(decoded, b'.' | b'/' | b'\\' | b'?' | b'#' | b'@' | b'%')
            {
                return true;
            }
            i += 3;
        } else {
            i += 1;
        }
    }
    false
}

fn validate_endpoint_url(provider: Provider, raw: &str) -> Result<Url> {
    if raw.is_empty()
        || raw.trim() != raw
        || raw.chars().any(|c| c.is_control() || c.is_whitespace())
        || raw.contains('?')
        || raw.contains('#')
        || raw.contains('@')
        || raw.contains('\\')
        || has_unsafe_percent_encoding(raw)
    {
        return Err(held());
    }

    let (scheme, after_scheme) = raw.split_once("://").ok_or_else(held)?;
    if !matches!(scheme, "https" | "http") || after_scheme.is_empty() {
        return Err(held());
    }
    let (authority, raw_path) = match after_scheme.find('/') {
        Some(idx) => (&after_scheme[..idx], &after_scheme[idx..]),
        None => (after_scheme, ""),
    };
    if authority.is_empty() || authority.contains('%') {
        return Err(held());
    }
    if !raw_path.is_empty() {
        if raw_path.contains("//") {
            return Err(held());
        }
        for seg in raw_path[1..].split('/') {
            if seg == "." || seg == ".." {
                return Err(held());
            }
        }
    }

    let url = Url::parse(raw).map_err(|_| held())?;
    if url.cannot_be_a_base()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(held());
    }

    let host = url.host_str().ok_or_else(held)?;
    match url.scheme() {
        "https" => {}
        "http" => {
            let trimmed = host.trim_start_matches('[').trim_end_matches(']');
            let ip: IpAddr = trimmed.parse().map_err(|_| held())?;
            if !ip.is_loopback() {
                return Err(held());
            }
        }
        _ => return Err(held()),
    }

    let path = url.path();
    if let Some(segments) = url.path_segments() {
        for seg in segments {
            if seg == "." || seg == ".." {
                return Err(held());
            }
        }
    }

    if provider == Provider::Slskd && !path.ends_with("/api/v0") {
        return Err(held());
    }

    Ok(url)
}

fn build_http_client() -> Result<reqwest::Client> {
    static SHARED_CLIENT: std::sync::OnceLock<std::result::Result<reqwest::Client, ()>> =
        std::sync::OnceLock::new();
    match SHARED_CLIENT.get_or_init(|| {
        let resolver =
            Arc::new(monarr_kernel::http::SsrfValidatingResolver::allow_private_block_metadata());
        reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .dns_resolver(resolver)
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(REQUEST_TIMEOUT)
            .user_agent("Monarr/0.1.0")
            .build()
            .map_err(|_| ())
    }) {
        Ok(client) => Ok(client.clone()),
        Err(()) => Err(held()),
    }
}

async fn dispatch_inspect(
    provider: Provider,
    http: &reqwest::Client,
    endpoint: &Url,
    target: &Target,
) -> Result<Observation> {
    match provider {
        Provider::Deluge => deluge::inspect(http, endpoint, target).await,
        Provider::Aria2 => aria2::inspect(http, endpoint, target).await,
        Provider::Rtorrent => rtorrent::inspect(http, endpoint, target).await,
        Provider::Slskd => slskd::inspect(http, endpoint, target).await,
    }
}

fn normalize_observation(obs: &Observation) -> Result<Vec<Part>> {
    if obs.identity.is_empty()
        || obs.identity.trim() != obs.identity
        || obs.identity.chars().any(char::is_control)
    {
        return Err(held());
    }
    if obs.files.is_empty() || obs.files.len() > MAX_FILES {
        return Err(held());
    }

    let mut seen = HashSet::with_capacity(obs.files.len());
    let mut normalized = Vec::with_capacity(obs.files.len());
    for part in &obs.files {
        let norm_path = normalize_manifest_path(&part.path)?;
        if !seen.insert(norm_path.clone()) {
            return Err(held());
        }
        normalized.push(Part {
            path: norm_path,
            bytes: part.bytes,
            selected: part.selected,
        });
    }
    Ok(normalized)
}

fn normalize_manifest_path(raw: &str) -> Result<String> {
    if raw.is_empty() || raw.chars().any(|c| c == '\0' || c.is_control()) {
        return Err(held());
    }

    let slash_norm = raw.replace('\\', "/");
    if slash_norm.starts_with("//") {
        return Err(held());
    }

    let (is_abs, rest) = if let Some(stripped) = slash_norm.strip_prefix('/') {
        (true, stripped)
    } else {
        (false, slash_norm.as_str())
    };

    if rest.is_empty() {
        return Err(held());
    }

    let mut segments = Vec::new();
    for (idx, seg) in rest.split('/').enumerate() {
        if seg.is_empty() || seg == "." || seg == ".." {
            return Err(held());
        }
        if idx == 0 {
            let bytes = seg.as_bytes();
            if bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
                return Err(held());
            }
        }
        segments.push(seg);
    }

    let joined = segments.join("/");
    if is_abs {
        Ok(format!("/{joined}"))
    } else {
        Ok(joined)
    }
}

fn verify_matching_observations(
    target: &Target,
    endpoint: &Url,
    first: &Observation,
    first_files: &[Part],
    second: &Observation,
    second_files: &[Part],
) -> Result<serde_json::Value> {
    if first.identity != second.identity || first_files != second_files {
        return Err(held());
    }

    let digest_before = compute_manifest_sha256(target, endpoint, &first.identity, first_files);
    let digest_after = compute_manifest_sha256(target, endpoint, &second.identity, second_files);
    if digest_before != digest_after {
        return Err(held());
    }

    if let Some(expected) = target.expected_manifest_sha256.as_deref() {
        if digest_after != expected {
            return Err(held());
        }
    }

    let file_count = u64::try_from(second_files.len()).map_err(|_| held())?;
    let mut selected_count: u64 = 0;
    let mut selected_bytes: u64 = 0;
    for part in second_files {
        if part.selected {
            selected_count = selected_count.checked_add(1).ok_or_else(held)?;
            selected_bytes = selected_bytes.checked_add(part.bytes).ok_or_else(held)?;
        }
    }

    Ok(serde_json::json!({
        "provider": target.provider,
        "read_only": true,
        "writes_enabled": false,
        "state": second.state.as_str(),
        "file_count": file_count,
        "selected_count": selected_count,
        "selected_bytes": selected_bytes,
        "manifest_sha256": digest_after,
    }))
}

fn compute_manifest_sha256(
    target: &Target,
    endpoint: &Url,
    backend_identity: &str,
    files: &[Part],
) -> String {
    let mut hasher = Sha256::new();
    hash_str(&mut hasher, MANIFEST_SCHEMA_VERSION);
    hash_str(&mut hasher, &target.provider);
    hash_str(&mut hasher, &target.instance);
    hash_str(&mut hasher, endpoint.as_str());
    hash_opt_str(&mut hasher, target.account.as_deref());
    hash_opt_str(&mut hasher, target.peer.as_deref());
    hash_str(&mut hasher, &target.job_id);
    hash_str(&mut hasher, backend_identity);
    hasher.update((files.len() as u64).to_be_bytes());
    for part in files {
        hash_str(&mut hasher, &part.path);
        hasher.update(part.bytes.to_be_bytes());
        hasher.update([u8::from(part.selected)]);
    }
    hex::encode(hasher.finalize())
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RetainedDependencyContract {
    pub workflow_key: &'static str,
    pub provider: &'static str,
    pub default_mode: &'static str,
    pub inspection_only_preserved: bool,
    pub requires_scoped_contract_proof: bool,
    pub standalone_isolated: bool,
    pub notes: &'static str,
}

/// Record each retained `P04-F` dependency independently while keeping
/// `monarr_bt.migrate` standalone and preserving inspection-only defaults.
pub fn retained_dependency_contracts() -> Vec<RetainedDependencyContract> {
    vec![
        RetainedDependencyContract {
            workflow_key: "deluge.transfer",
            provider: "deluge",
            default_mode: "inspection_only",
            inspection_only_preserved: true,
            requires_scoped_contract_proof: true,
            standalone_isolated: false,
            notes: "Selected-instance paused submission, file/priority readback, lost-response recovery, and ambiguous-match freeze.",
        },
        RetainedDependencyContract {
            workflow_key: "rtorrent.transfer",
            provider: "rtorrent",
            default_mode: "inspection_only",
            inspection_only_preserved: true,
            requires_scoped_contract_proof: true,
            standalone_isolated: false,
            notes: "Refuses unknown identity, verifies XML-RPC f.multicall file slots and stopped state, reversible load.raw/d.erase.",
        },
        RetainedDependencyContract {
            workflow_key: "aria2.transfer",
            provider: "aria2",
            default_mode: "inspection_only",
            inspection_only_preserved: true,
            requires_scoped_contract_proof: true,
            standalone_isolated: false,
            notes: "Verifies exact payload manifest + select-file, explicitly rejects unsupported BT controls.",
        },
        RetainedDependencyContract {
            workflow_key: "monarr_bt.migrate",
            provider: "monarr_bt",
            default_mode: "standalone_retained",
            inspection_only_preserved: true,
            requires_scoped_contract_proof: false,
            standalone_isolated: true,
            notes: "Preserved standalone; never auto-wired into external BT adapters or transition write routes.",
        },
    ]
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ScopedManifestSlot {
    pub path: String,
    pub bytes: u64,
    pub selected: bool,
}

#[derive(Clone, Debug)]
pub struct ScopedHandoffRequest {
    pub instance: String,
    pub endpoint: String,
    pub secret: SecretString,
    pub account: Option<String>,
    pub job_id: String,
    pub marker: String,
    pub save_dir: String,
    pub payload_uri_or_hex: String,
    pub expected_slots: Vec<ScopedManifestSlot>,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ScopedHandoffReceipt {
    pub workflow_key: &'static str,
    pub instance: String,
    pub identity: String,
    pub paused: bool,
    pub files_verified: bool,
    pub manifest_sha256: String,
    pub created_by_attempt: bool,
}

pub(super) fn validate_scoped_request_common(
    provider: Provider,
    req: &ScopedHandoffRequest,
) -> Result<(Url, reqwest::Client)> {
    validate_instance_name(&req.instance)?;
    validate_job_id(&req.job_id)?;
    if req.marker.trim().is_empty()
        || req.marker.chars().any(char::is_control)
        || req.save_dir.trim().is_empty()
        || req.save_dir.chars().any(char::is_control)
        || req.expected_slots.is_empty()
        || req.expected_slots.len() > MAX_FILES
    {
        return Err(held());
    }
    for slot in &req.expected_slots {
        let _ = normalize_manifest_path(&slot.path)?;
    }
    let endpoint = validate_endpoint_url(provider, &req.endpoint)?;
    let http = build_http_client()?;
    Ok((endpoint, http))
}

pub(super) fn verify_scoped_slots(
    expected: &[ScopedManifestSlot],
    observed: &[Part],
) -> Result<()> {
    if expected.len() != observed.len() {
        return Err(held());
    }
    for (exp, obs) in expected.iter().zip(observed.iter()) {
        let exp_norm = normalize_manifest_path(&exp.path)?;
        let obs_norm = normalize_manifest_path(&obs.path)?;
        if exp_norm != obs_norm || exp.bytes != obs.bytes || exp.selected != obs.selected {
            return Err(held());
        }
    }
    Ok(())
}

pub(super) fn scoped_manifest_digest(
    workflow_key: &str,
    instance: &str,
    identity: &str,
    observed: &[Part],
) -> String {
    let mut hasher = Sha256::new();
    hash_str(&mut hasher, MANIFEST_SCHEMA_VERSION);
    hash_str(&mut hasher, workflow_key);
    hash_str(&mut hasher, instance);
    hash_str(&mut hasher, identity);
    hasher.update((observed.len() as u64).to_be_bytes());
    for part in observed {
        let norm = normalize_manifest_path(&part.path).unwrap_or_else(|_| part.path.clone());
        hash_str(&mut hasher, &norm);
        hasher.update(part.bytes.to_be_bytes());
        hasher.update([u8::from(part.selected)]);
    }
    hex::encode(hasher.finalize())
}

fn hash_str(hasher: &mut Sha256, value: &str) {
    let bytes = value.as_bytes();
    hasher.update((bytes.len() as u64).to_be_bytes());
    hasher.update(bytes);
}

fn hash_opt_str(hasher: &mut Sha256, value: Option<&str>) {
    match value {
        Some(v) => {
            hasher.update([1u8]);
            hash_str(hasher, v);
        }
        None => {
            hasher.update([0u8]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{http::StatusCode, routing::get, Router};

    fn sample_target(provider: &str, endpoint: &str) -> Target {
        Target {
            provider: provider.to_string(),
            instance: "seedbox-01".to_string(),
            endpoint: endpoint.to_string(),
            job_id: "job-123".to_string(),
            secret: SecretString::from("super-secret"),
            account: None,
            peer: (provider == "slskd").then(|| "peer-alice".to_string()),
            expected_manifest_sha256: None,
        }
    }

    #[tokio::test]
    async fn inspect_json_rejects_oversized_or_unknown_fields_or_empty_secret() {
        let oversized = vec![b' '; MAX_INPUT_BYTES + 1];
        assert!(inspect_json(&oversized).await.is_err());
        assert!(inspect_json(b"").await.is_err());

        let unknown_field = br#"{
            "provider":"deluge",
            "instance":"box1",
            "endpoint":"http://127.0.0.1:8112/json",
            "job_id":"abc",
            "secret":"pw",
            "action":"resume"
        }"#;
        assert!(inspect_json(unknown_field).await.is_err());

        let empty_secret = br#"{
            "provider":"deluge",
            "instance":"box1",
            "endpoint":"http://127.0.0.1:8112/json",
            "job_id":"abc",
            "secret":""
        }"#;
        assert!(inspect_json(empty_secret).await.is_err());
    }

    #[test]
    fn validate_target_rejects_bad_providers_instances_endpoints_and_account_peer() {
        let mut t = sample_target("qbit", "http://127.0.0.1:8080/rpc");
        assert!(validate_target(&t).is_err());

        t = sample_target("deluge", "http://127.0.0.1:8112/json");
        t.instance = "".to_string();
        assert!(validate_target(&t).is_err());
        t.instance = "a".repeat(65);
        assert!(validate_target(&t).is_err());
        t.instance = "bad/name".to_string();
        assert!(validate_target(&t).is_err());
        t.instance = "..".to_string();
        assert!(validate_target(&t).is_err());

        for bad_url in [
            "http://localhost:8112/json",
            "http://192.168.1.10:8112/json",
            "ftp://127.0.0.1:8112/json",
            "https://user:pass@example.com/json",
            "https://@example.com/json",
            "https://example.com/json?a=1",
            "https://example.com/json#frag",
            "https://example.com/a/../json",
            "https://example.com/a/./json",
            "https://example.com/a/..",
            "https://example.com/a/%2e%2e/json",
            "https://example.com/a/.%2e/json",
            "https://example.com/a/%2e./json",
            "https://example.com/a/%2E%2E/json",
            "https://example.com/a%2fjson",
            "https://example.com/a%5cjson",
            "https://example.com/a//json",
            "https://example.com/a\\json",
            "https://example.com/json%0d%0a",
            "https://example.com/json%00",
            "https://example.com/js\non",
            "https:///json",
            "https://example.com/a%2",
            "https://example.com/a%252e/json",
        ] {
            let bad = sample_target("deluge", bad_url);
            assert!(validate_target(&bad).is_err(), "expected err for {bad_url}");
        }

        let valid_tls = sample_target("deluge", "https://seedbox.example:8443/deluge/json");
        assert!(validate_target(&valid_tls).is_ok());

        let valid_v6 = sample_target("aria2", "http://[::1]:6800/jsonrpc");
        assert!(validate_target(&valid_v6).is_ok());

        let bad_slskd = sample_target("slskd", "http://127.0.0.1:5030/api/v1");
        assert!(validate_target(&bad_slskd).is_err());

        let mut good_slskd = sample_target("slskd", "http://127.0.0.1:5030/api/v0");
        assert!(validate_target(&good_slskd).is_ok());
        good_slskd.peer = None;
        assert!(validate_target(&good_slskd).is_err());

        let mut ineligible_peer = sample_target("deluge", "http://127.0.0.1:8112/json");
        ineligible_peer.peer = Some("peer-alice".to_string());
        assert!(validate_target(&ineligible_peer).is_err());

        let mut ineligible_acct = sample_target("aria2", "http://127.0.0.1:6800/jsonrpc");
        ineligible_acct.account = Some("admin".to_string());
        assert!(validate_target(&ineligible_acct).is_err());

        let mut rtorrent_acct = sample_target("rtorrent", "https://seedbox.example/RPC2");
        rtorrent_acct.account = Some("rpcuser".to_string());
        assert!(validate_target(&rtorrent_acct).is_ok());
        rtorrent_acct.account = Some("bad:user".to_string());
        assert!(validate_target(&rtorrent_acct).is_err());
    }

    #[test]
    fn manifest_path_normalization_and_observation_checks() {
        assert_eq!(
            normalize_manifest_path("Album\\01 Track.flac").unwrap(),
            "Album/01 Track.flac"
        );
        assert_eq!(
            normalize_manifest_path("\\downloads\\complete\\file.mkv").unwrap(),
            "/downloads/complete/file.mkv"
        );
        assert_eq!(
            normalize_manifest_path("/downloads/file.mkv").unwrap(),
            "/downloads/file.mkv"
        );

        for bad in [
            "",
            "/",
            "\\",
            "../secret",
            "a/../../b",
            "a/./b",
            "//server/share/file",
            "\\\\server\\share\\file",
            "C:\\Windows\\file",
            "a//b",
            "a/",
            "bad\0file",
        ] {
            assert!(
                normalize_manifest_path(bad).is_err(),
                "expected err for {bad}"
            );
        }

        let dup = Observation {
            identity: "id-1".to_string(),
            state: State::Complete,
            files: vec![
                Part {
                    path: "a\\b.txt".to_string(),
                    bytes: 10,
                    selected: true,
                },
                Part {
                    path: "a/b.txt".to_string(),
                    bytes: 10,
                    selected: true,
                },
            ],
        };
        assert!(normalize_observation(&dup).is_err());
    }

    #[test]
    fn verify_matching_observations_enforces_identity_order_pin_and_checked_sum() {
        let mut target = sample_target("deluge", "https://seedbox.example/json");
        let endpoint = validate_endpoint_url(Provider::Deluge, &target.endpoint).unwrap();
        let obs1 = Observation {
            identity: "hash-1".to_string(),
            state: State::Active,
            files: vec![
                Part {
                    path: "dir\\a.mkv".to_string(),
                    bytes: 100,
                    selected: true,
                },
                Part {
                    path: "dir/b.nfo".to_string(),
                    bytes: 25,
                    selected: false,
                },
            ],
        };
        let obs2 = Observation {
            identity: "hash-1".to_string(),
            state: State::Complete,
            files: obs1.files.clone(),
        };
        let norm1 = normalize_observation(&obs1).unwrap();
        let norm2 = normalize_observation(&obs2).unwrap();

        let res =
            verify_matching_observations(&target, &endpoint, &obs1, &norm1, &obs2, &norm2).unwrap();
        assert_eq!(res["provider"], "deluge");
        assert_eq!(res["read_only"], true);
        assert_eq!(res["writes_enabled"], false);
        assert_eq!(res["state"], "complete");
        assert_eq!(res["file_count"], 2);
        assert_eq!(res["selected_count"], 1);
        assert_eq!(res["selected_bytes"], 100);
        let digest = res["manifest_sha256"].as_str().unwrap().to_string();
        assert_eq!(digest.len(), 64);

        // Secret change must not affect manifest digest.
        target.secret = SecretString::from("different-secret");
        let res_secret =
            verify_matching_observations(&target, &endpoint, &obs1, &norm1, &obs2, &norm2).unwrap();
        assert_eq!(res_secret["manifest_sha256"], digest);

        // Expected manifest pin succeeds on match and fails on mismatch.
        target.expected_manifest_sha256 = Some(digest);
        assert!(
            verify_matching_observations(&target, &endpoint, &obs1, &norm1, &obs2, &norm2).is_ok()
        );
        target.expected_manifest_sha256 = Some("0".repeat(64));
        assert!(
            verify_matching_observations(&target, &endpoint, &obs1, &norm1, &obs2, &norm2).is_err()
        );
        target.expected_manifest_sha256 = None;

        // Changed identity fails.
        let mut changed_id = obs2.clone();
        changed_id.identity = "hash-2".to_string();
        assert!(verify_matching_observations(
            &target,
            &endpoint,
            &obs1,
            &norm1,
            &changed_id,
            &norm2
        )
        .is_err());

        // Checked arithmetic overflow fails.
        let overflow = Observation {
            identity: "hash-1".to_string(),
            state: State::Complete,
            files: vec![
                Part {
                    path: "a".to_string(),
                    bytes: u64::MAX,
                    selected: true,
                },
                Part {
                    path: "b".to_string(),
                    bytes: 1,
                    selected: true,
                },
            ],
        };
        let norm_over = normalize_observation(&overflow).unwrap();
        assert!(verify_matching_observations(
            &target, &endpoint, &overflow, &norm_over, &overflow, &norm_over
        )
        .is_err());
    }

    #[tokio::test]
    async fn body_enforces_exact_200_and_2mib_cap() {
        let app = Router::new()
            .route("/ok", get(|| async { (StatusCode::OK, "ok") }))
            .route(
                "/created",
                get(|| async { (StatusCode::CREATED, "created") }),
            )
            .route(
                "/big",
                get(|| async { (StatusCode::OK, vec![b'a'; MAX_RESPONSE_BYTES + 1]) }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = build_http_client().unwrap();

        let resp_ok = client
            .get(format!("http://{addr}/ok"))
            .send()
            .await
            .unwrap();
        assert_eq!(body(resp_ok).await.unwrap(), b"ok");

        let resp_created = client
            .get(format!("http://{addr}/created"))
            .send()
            .await
            .unwrap();
        assert!(body(resp_created).await.is_err());

        let resp_big = client
            .get(format!("http://{addr}/big"))
            .send()
            .await
            .unwrap();
        assert!(body(resp_big).await.is_err());
    }

    #[tokio::test]
    async fn inspect_json_preserves_paused_read_only_observations_without_cookie_leak() {
        use axum::{
            extract::State as AxumState,
            http::HeaderMap,
            response::{IntoResponse, Response},
            routing::post,
            Json,
        };
        use serde_json::{json, Value};
        use std::sync::Mutex;

        const HASH: &str = "0123456789abcdef0123456789abcdef01234567";

        #[derive(Default)]
        struct DelugeCookieCheck {
            seq: u64,
            active_sessions: HashSet<String>,
            login_cookie_headers: Vec<Option<String>>,
            methods: Vec<String>,
        }

        async fn handler(
            AxumState(state): AxumState<Arc<Mutex<DelugeCookieCheck>>>,
            headers: HeaderMap,
            Json(req): Json<Value>,
        ) -> Response {
            let mut guard = state.lock().unwrap();
            let method = req["method"].as_str().unwrap().to_string();
            let id = req["id"].as_u64().unwrap();
            let cookie = headers
                .get(axum::http::header::COOKIE)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);
            guard.methods.push(method.clone());

            match method.as_str() {
                "auth.login" => {
                    guard.login_cookie_headers.push(cookie);
                    guard.seq += 1;
                    let sid = format!("deluge-sid-{}", guard.seq);
                    guard.active_sessions.insert(sid.clone());
                    let mut h = HeaderMap::new();
                    h.insert(
                        axum::http::header::SET_COOKIE,
                        format!("_session_id={sid}; HttpOnly; Path=/")
                            .parse()
                            .unwrap(),
                    );
                    (
                        StatusCode::OK,
                        h,
                        Json(json!({"id": id, "result": true, "error": null})),
                    )
                        .into_response()
                }
                "web.connected" => {
                    let expected = format!("_session_id=deluge-sid-{}", guard.seq);
                    assert_eq!(cookie.as_deref(), Some(expected.as_str()));
                    Json(json!({"id": id, "result": true, "error": null})).into_response()
                }
                "core.get_torrent_status" => {
                    let expected = format!("_session_id=deluge-sid-{}", guard.seq);
                    assert_eq!(cookie.as_deref(), Some(expected.as_str()));
                    Json(json!({
                        "id": id,
                        "result": {
                            "hash": HASH,
                            "paused": true,
                            "state": "Paused",
                            "files": [
                                {"index": 0, "path": "Show/ep01.mkv", "size": 4096},
                                {"index": 1, "path": "Show/sample.mkv", "size": 256}
                            ],
                            "file_priorities": [4, 0]
                        },
                        "error": null
                    }))
                    .into_response()
                }
                "auth.delete_session" => {
                    let expected_sid = format!("deluge-sid-{}", guard.seq);
                    assert_eq!(
                        cookie.as_deref(),
                        Some(format!("_session_id={expected_sid}").as_str())
                    );
                    assert!(guard.active_sessions.remove(&expected_sid));
                    Json(json!({"id": id, "result": true, "error": null})).into_response()
                }
                other => panic!("unexpected mutation/method: {other}"),
            }
        }

        let state = Arc::new(Mutex::new(DelugeCookieCheck::default()));
        let app = Router::new()
            .route("/json", post(handler))
            .with_state(Arc::clone(&state));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let payload = serde_json::to_vec(&json!({
            "provider": "deluge",
            "instance": "deluge-paused",
            "endpoint": format!("http://{addr}/json"),
            "job_id": HASH,
            "secret": "deluge-pw"
        }))
        .unwrap();

        let first = inspect_json(&payload).await.unwrap();
        let second = inspect_json(&payload).await.unwrap();
        assert_eq!(first, second);
        assert_eq!(first["provider"], "deluge");
        assert_eq!(first["read_only"], true);
        assert_eq!(first["writes_enabled"], false);
        assert_eq!(first["state"], "paused");
        assert_eq!(first["file_count"], 2);
        assert_eq!(first["selected_count"], 1);
        assert_eq!(first["selected_bytes"], 4096);

        let guard = state.lock().unwrap();
        assert!(guard.active_sessions.is_empty());
        assert_eq!(guard.methods.len(), 16);
        assert_eq!(guard.login_cookie_headers.len(), 4);
        assert!(
            guard.login_cookie_headers.iter().all(Option::is_none),
            "stale session cookies must never leak into subsequent auth.login probes"
        );
    }

    #[test]
    fn p04f_retained_dependency_contracts_recorded_independently_preserving_monarr_bt_standalone() {
        let contracts = retained_dependency_contracts();
        let keys: Vec<&str> = contracts.iter().map(|c| c.workflow_key).collect();
        assert_eq!(
            keys,
            vec![
                "deluge.transfer",
                "rtorrent.transfer",
                "aria2.transfer",
                "monarr_bt.migrate"
            ]
        );
        for c in &contracts {
            assert!(c.inspection_only_preserved);
        }
        let bt = contracts
            .iter()
            .find(|c| c.workflow_key == "monarr_bt.migrate")
            .unwrap();
        assert!(bt.standalone_isolated);
        assert_eq!(bt.default_mode, "standalone_retained");
    }
}
