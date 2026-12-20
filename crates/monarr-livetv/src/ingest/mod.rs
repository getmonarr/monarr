pub mod m3u;
pub mod onboarding;
pub mod xtream;

use monarr_core::{redact_url_secrets, EventBus, MonarrError, Result, SecretString, SecretVault};
use monarr_db::livetv::LiveTvSourceRow;
use monarr_db::Database;
use monarr_kernel::HttpClientPool;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use zeroize::Zeroize;

/// Write-only credentials payload sealed inside `secrets_vault` under `livetv.source.<id>`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SourceSecretPayload {
    /// For `m3u` sources: HTTP(S) playlist URL.
    #[serde(default)]
    pub url: Option<String>,
    /// For local `m3u` file sources: filesystem path (must be readable under container mounts).
    #[serde(default)]
    pub file_path: Option<String>,
    /// For `xtream` sources: base server URL (e.g. `https://provider.example:8080`).
    #[serde(default)]
    pub server_url: Option<String>,
    /// For `xtream` sources: account username.
    #[serde(default)]
    pub username: Option<String>,
    /// For `xtream` sources: account password.
    #[serde(default)]
    pub password: Option<String>,
    /// Optional custom HTTP headers (e.g. `Referer`, `Authorization`).
    #[serde(default)]
    pub headers: HashMap<String, String>,
}

impl Drop for SourceSecretPayload {
    fn drop(&mut self) {
        if let Some(s) = &mut self.url {
            s.zeroize();
        }
        if let Some(s) = &mut self.file_path {
            s.zeroize();
        }
        if let Some(s) = &mut self.server_url {
            s.zeroize();
        }
        if let Some(s) = &mut self.username {
            s.zeroize();
        }
        if let Some(s) = &mut self.password {
            s.zeroize();
        }
        for (_, v) in self.headers.iter_mut() {
            v.zeroize();
        }
    }
}

/// Summary returned after syncing a Live TV provider source.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SourceSyncSummary {
    pub source_id: String,
    pub source_name: String,
    pub kind: String,
    pub streams_synced: usize,
    pub vod_synced: usize,
    pub series_synced: usize,
    pub marked_stale: usize,
    pub account_status: Option<String>,
    pub account_expires_at: Option<i64>,
    pub upstream_max_conns: Option<i64>,
    pub duration_ms: u64,
    #[serde(default)]
    pub warning: Option<String>,
}

/// Strictly sanitize a provider-supplied container extension to lowercase ASCII `[a-z0-9]{1,8}`.
/// Rejects path separators, dots, traversal sequences, whitespace, and non-ASCII bytes.
pub fn sanitize_container_ext(raw: Option<&str>, fallback: &str) -> String {
    let clean_fallback = {
        let f = fallback.trim().trim_start_matches('.').to_ascii_lowercase();
        if !f.is_empty() && f.len() <= 8 && f.bytes().all(|b| b.is_ascii_alphanumeric()) {
            f
        } else {
            "ts".to_string()
        }
    };
    let Some(s) = raw.map(|v| v.trim().trim_start_matches('.')) else {
        return clean_fallback;
    };
    if s.is_empty() || s.len() > 8 || !s.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return clean_fallback;
    }
    s.to_ascii_lowercase()
}

/// Percent-encode an arbitrary UTF-8 string as a single RFC 3986 URL path segment.
pub fn encode_url_path_segment(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for b in raw.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            const HEX: &[u8; 16] = b"0123456789ABCDEF";
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
    }
    out
}

/// Compute a stable deterministic stream row ID for `(source_id, stream_kind, external_id)` so
/// re-sync upserts preserve the exact `id` bound to AES-GCM AAD `"monarr-livetv-url-v1:<id>"`.
pub fn deterministic_stream_id(source_id: &str, stream_kind: &str, external_id: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"monarr-livetv-stream-id-v1:");
    hasher.update(source_id.as_bytes());
    hasher.update(b":");
    hasher.update(stream_kind.as_bytes());
    hasher.update(b":");
    hasher.update(external_id.as_bytes());
    let digest = hex::encode(hasher.finalize());
    format!("st-{}", &digest[..24])
}

/// Compute the Vault key name for a Live TV source.
pub fn source_vault_key(source_id: &str) -> String {
    format!("livetv.source.{source_id}")
}

/// Compute the Vault key name for a Live TV EPG source.
pub fn epg_vault_key(epg_source_id: &str) -> String {
    format!("livetv.epg.{epg_source_id}")
}

/// Seal and persist a `SourceSecretPayload` inside `secrets_vault` (AES-256-GCM).
pub async fn store_source_secret(
    db: &Database,
    vault: &SecretVault,
    source_id: &str,
    label: &str,
    payload: &SourceSecretPayload,
) -> Result<String> {
    let key = source_vault_key(source_id);
    let json_str = serde_json::to_string(payload)
        .map_err(|e| MonarrError::Internal(format!("serialize source secret: {e}")))?;
    let (ct, nonce) = vault.seal(&key, &json_str)?;
    let hint = payload
        .server_url
        .as_deref()
        .or(payload.url.as_deref())
        .map(redact_url_secrets)
        .unwrap_or_else(|| "configured".into());
    db.upsert_vault_secret(&key, &ct, &nonce, label, &hint)
        .await?;
    Ok(key)
}

/// Open and deserialize a `SourceSecretPayload` from `secrets_vault`.
pub async fn load_source_secret(
    db: &Database,
    vault: &SecretVault,
    vault_secret_key: &str,
) -> Result<Option<SourceSecretPayload>> {
    let Some(blob) = db.get_vault_secret_blob(vault_secret_key).await? else {
        return Ok(None);
    };
    let secret: SecretString = vault.open(vault_secret_key, &blob.ciphertext, &blob.nonce)?;
    let raw = secret.expose_secret().trim();
    if raw.is_empty() {
        return Ok(None);
    }
    let parsed: SourceSecretPayload = serde_json::from_str(raw).map_err(|e| {
        MonarrError::Parse(format!(
            "corrupted vault payload for '{vault_secret_key}': {e}"
        ))
    })?;
    Ok(Some(parsed))
}

/// Seal a generic JSON secret payload into `secrets_vault`.
pub async fn store_json_vault_secret<T: Serialize>(
    db: &Database,
    vault: &SecretVault,
    key: &str,
    label: &str,
    hint: &str,
    payload: &T,
) -> Result<()> {
    let json_str = serde_json::to_string(payload)
        .map_err(|e| MonarrError::Internal(format!("serialize vault json: {e}")))?;
    let (ct, nonce) = vault.seal(key, &json_str)?;
    db.upsert_vault_secret(key, &ct, &nonce, label, hint).await
}

/// Open a generic JSON secret payload from `secrets_vault`.
pub async fn load_json_vault_secret<T: for<'de> Deserialize<'de>>(
    db: &Database,
    vault: &SecretVault,
    key: &str,
) -> Result<Option<T>> {
    let Some(blob) = db.get_vault_secret_blob(key).await? else {
        return Ok(None);
    };
    let secret = vault.open(key, &blob.ciphertext, &blob.nonce)?;
    let raw = secret.expose_secret().trim();
    if raw.is_empty() {
        return Ok(None);
    }
    let parsed = serde_json::from_str(raw)
        .map_err(|e| MonarrError::Parse(format!("corrupted vault payload for '{key}': {e}")))?;
    Ok(Some(parsed))
}

/// Parse `filter_groups_json` into a lowercased allowlist set (empty = allow all groups).
pub fn parse_filter_groups(raw_json: &str) -> HashSet<String> {
    let Ok(list) = serde_json::from_str::<Vec<String>>(raw_json) else {
        return HashSet::new();
    };
    list.into_iter()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect()
}

/// Validate that a local M3U/XMLTV source path contains no `..` or NUL bytes, resolves to a
/// regular file, and stays strictly inside one of `allowed_local_roots` (default `<data_dir>/imports`)
/// after symlink canonicalization.
pub fn validate_contained_local_source_path(
    raw: &str,
    data_dir: &Path,
    allowed_local_roots: &[PathBuf],
) -> Result<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return Err(MonarrError::Policy(
            "local source path is empty or contains NUL byte".into(),
        ));
    }
    let candidate = Path::new(trimmed);
    if candidate
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        return Err(MonarrError::Policy(format!(
            "local source path '{trimmed}' must not contain '..'"
        )));
    }
    let default_root = data_dir.join("imports");
    let roots: Vec<PathBuf> = if allowed_local_roots.is_empty() {
        vec![default_root.clone()]
    } else {
        allowed_local_roots
            .iter()
            .filter(|p| !p.as_os_str().is_empty())
            .cloned()
            .collect()
    };
    let candidate_abs = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        default_root.join(candidate)
    };
    let canon_roots: Vec<PathBuf> = roots
        .iter()
        .filter_map(|r| std::fs::canonicalize(r).ok())
        .filter(|r| r.is_dir())
        .collect();
    if canon_roots.is_empty() {
        return Err(MonarrError::Policy(format!(
            "no configured local import root exists on disk (create '{}/imports' or configure livetv.allowed_local_roots)",
            data_dir.display()
        )));
    }
    let canon_file = std::fs::canonicalize(&candidate_abs).map_err(|e| {
        MonarrError::Policy(format!(
            "local source path '{trimmed}' cannot be resolved inside allowed import roots: {e}"
        ))
    })?;
    if !canon_file.is_file() {
        return Err(MonarrError::Policy(format!(
            "local source path '{trimmed}' is not a regular file"
        )));
    }
    if !canon_roots.iter().any(|root| canon_file.starts_with(root)) {
        return Err(MonarrError::Policy(format!(
            "local source path '{trimmed}' escapes allowed import roots (place file under '{}/imports' or add root to livetv.allowed_local_roots)",
            data_dir.display()
        )));
    }
    Ok(canon_file)
}

/// Dispatch ingestion for any configured `LiveTvSourceRow` (defaulting local root to `<data_dir>/imports`).
pub async fn sync_source(
    db: &Database,
    vault: &SecretVault,
    http: &HttpClientPool,
    events: &EventBus,
    data_dir: &Path,
    source: &LiveTvSourceRow,
) -> Result<SourceSyncSummary> {
    sync_source_with_allowed_roots(db, vault, http, events, data_dir, &[], source).await
}

/// Dispatch ingestion for any configured `LiveTvSourceRow`, enforcing `allowed_local_roots`
/// containment on local `file_path` sources.
pub async fn sync_source_with_allowed_roots(
    db: &Database,
    vault: &SecretVault,
    http: &HttpClientPool,
    events: &EventBus,
    data_dir: &Path,
    allowed_local_roots: &[PathBuf],
    source: &LiveTvSourceRow,
) -> Result<SourceSyncSummary> {
    let res = match source.kind.trim().to_ascii_lowercase().as_str() {
        "m3u" => {
            m3u::sync_m3u_source_with_allowed_roots(
                db,
                vault,
                http,
                data_dir,
                allowed_local_roots,
                source,
            )
            .await
        }
        "xtream" => xtream::sync_xtream_source(db, vault, http, events, data_dir, source).await,
        "custom" | "monarr_virtual" => {
            let now = std::time::Instant::now();
            db.update_livetv_source_sync_status(
                &source.id,
                source.last_sync_streams,
                None,
                None,
                None,
                None,
            )
            .await?;
            Ok(SourceSyncSummary {
                source_id: source.id.clone(),
                source_name: source.name.clone(),
                kind: source.kind.clone(),
                streams_synced: usize::try_from(source.last_sync_streams).unwrap_or(0),
                duration_ms: now.elapsed().as_millis() as u64,
                ..Default::default()
            })
        }
        other => Err(MonarrError::Parse(format!(
            "unsupported live tv source kind '{other}'"
        ))),
    };

    if let Err(ref err) = res {
        let msg = monarr_kernel::redact_error(err);
        let _ = db
            .update_livetv_source_sync_status(
                &source.id,
                source.last_sync_streams,
                None,
                None,
                None,
                Some(msg.clone()),
            )
            .await;
        events.publish(monarr_core::MonarrEvent::LiveTvSourceAlert {
            source_id: source.id.clone(),
            source_name: source.name.clone(),
            alert_kind: "sync_failed".into(),
            detail: msg,
            expires_at: None,
            at: chrono::Utc::now(),
        });
    }

    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_container_ext_and_encode_url_path_segment_reject_injection() {
        assert_eq!(sanitize_container_ext(Some("MP4"), "ts"), "mp4");
        assert_eq!(sanitize_container_ext(Some(".mkv"), "ts"), "mkv");
        assert_eq!(sanitize_container_ext(Some("../evil"), "ts"), "ts");
        assert_eq!(sanitize_container_ext(Some("mp4/../../x"), "ts"), "ts");
        assert_eq!(sanitize_container_ext(Some("toolongext1"), "ts"), "ts");
        assert_eq!(sanitize_container_ext(Some("m p4"), "mkv"), "mkv");
        assert_eq!(sanitize_container_ext(None, "../bad"), "ts");
        assert_eq!(
            encode_url_path_segment("u/s?e#r %+1~._-"),
            "u%2Fs%3Fe%23r%20%25%2B1~._-"
        );
    }
}
