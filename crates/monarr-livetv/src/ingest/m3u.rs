pub use crate::ingest::validate_contained_local_source_path;
use crate::ingest::{
    deterministic_stream_id, load_source_secret, parse_filter_groups, SourceSecretPayload,
    SourceSyncSummary,
};
use chrono::Utc;
use monarr_core::{MonarrError, Result, SecretVault};
use monarr_db::livetv::{encrypt_livetv_stream_url, LiveTvSourceRow, LiveTvStreamRow};
use monarr_db::Database;
use monarr_kernel::{
    send_with_ssrf_redirects_with_policy, HttpClientPool, IpScopePolicy, MAX_SSRF_REDIRECT_HOPS,
};
use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs::File;
use std::io::{BufRead, BufReader, Cursor};
use std::path::{Path, PathBuf};
use std::time::Instant;
use tokio::io::AsyncWriteExt;
use url::Url;

/// Hard download cap (`128 MiB`) for remote M3U playlists to protect `--read-only` / 256 MiB bounds.
pub const MAX_M3U_DOWNLOAD_BYTES: u64 = 128 * 1024 * 1024;
/// Hard per-line cap (`64 KiB`) so a single newline-free M3U payload cannot spike RAM.
pub const MAX_M3U_LINE_BYTES: usize = 64 * 1024;
const M3U_BATCH_SIZE: usize = 500;

/// Read a single byte line from `reader` into `raw_buf` up to `max_bytes` (inclusive of `\n`).
/// Returns `Ok(0)` on EOF and fails closed with `MonarrError::Parse` if a line exceeds `max_bytes`.
pub(crate) fn read_line_bounded<R: BufRead>(
    reader: &mut R,
    raw_buf: &mut Vec<u8>,
    max_bytes: usize,
) -> Result<usize> {
    raw_buf.clear();
    loop {
        let chunk = reader
            .fill_buf()
            .map_err(|e| MonarrError::Parse(format!("failed reading M3U stream: {e}")))?;
        if chunk.is_empty() {
            return Ok(raw_buf.len());
        }
        if let Some(nl_pos) = chunk.iter().position(|&b| b == b'\n') {
            let take_len = nl_pos + 1;
            if raw_buf.len().saturating_add(take_len) > max_bytes {
                return Err(MonarrError::Parse(format!(
                    "M3U line exceeds {max_bytes} byte limit"
                )));
            }
            raw_buf.extend_from_slice(&chunk[..take_len]);
            reader.consume(take_len);
            return Ok(raw_buf.len());
        }
        if raw_buf.len().saturating_add(chunk.len()) > max_bytes {
            return Err(MonarrError::Parse(format!(
                "M3U line exceeds {max_bytes} byte limit"
            )));
        }
        let len = chunk.len();
        raw_buf.extend_from_slice(chunk);
        reader.consume(len);
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct M3uEntry {
    pub external_id: String,
    pub display_name: String,
    pub stream_url: String,
    pub tvg_id: Option<String>,
    pub tvg_name: Option<String>,
    pub tvg_logo: Option<String>,
    pub group_title: Option<String>,
    pub tvg_chno: Option<f64>,
    pub catchup: Option<String>,
    pub catchup_days: Option<i64>,
    pub catchup_source: Option<String>,
    pub container_ext: Option<String>,
}

#[derive(Default)]
struct PendingExtinf {
    tvg_id: Option<String>,
    tvg_name: Option<String>,
    tvg_logo: Option<String>,
    group_title: Option<String>,
    tvg_chno: Option<f64>,
    catchup: Option<String>,
    catchup_days: Option<i64>,
    catchup_source: Option<String>,
    display_name: String,
}

/// RAII temp-file cleanup guard so M3U downloads under `<data_dir>/cache/m3u-tmp/` never leak.
struct TempFileGuard(PathBuf);

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Parse an in-memory M3U/M3U8 string into validated entries (strips `#EXTVLCOPT:` / `#KODIPROP:`).
pub fn parse_m3u_str(
    content: &str,
    filter_groups: &HashSet<String>,
    max_streams_cap: usize,
) -> Vec<M3uEntry> {
    let mut out = Vec::new();
    let _ = parse_m3u_reader(
        BufReader::new(Cursor::new(content.as_bytes())),
        filter_groups,
        max_streams_cap,
        |entry| {
            out.push(entry);
            Ok(())
        },
    );
    out
}

/// Streaming O(1)-RAM M3U parser invoking `on_entry` for each validated stream.
///
/// - Handles `#EXTM3U`, `#EXTINF`, `tvg-id`, `tvg-name`, `tvg-logo`, `group-title`,
///   `tvg-chno` (integer or decimal), `catchup`, `catchup-days`, `catchup-source`.
/// - Strips `#EXTVLCOPT:` and `#KODIPROP:` directives completely (never stored or forwarded).
/// - Enforces `filter_groups` allowlist (if non-empty) and `max_streams_cap`.
/// - Rejects non-`http(s)` or malformed stream URLs.
pub fn parse_m3u_reader<R, F>(
    mut reader: R,
    filter_groups: &HashSet<String>,
    max_streams_cap: usize,
    mut on_entry: F,
) -> Result<usize>
where
    R: BufRead,
    F: FnMut(M3uEntry) -> Result<()>,
{
    let cap = if max_streams_cap == 0 {
        25_000
    } else {
        max_streams_cap
    };
    let mut raw_line = Vec::with_capacity(512);
    let mut pending: Option<PendingExtinf> = None;
    let mut emitted = 0usize;
    let mut seen_ext_ids: HashSet<String> = HashSet::new();

    loop {
        let n = read_line_bounded(&mut reader, &mut raw_line, MAX_M3U_LINE_BYTES)?;
        if n == 0 {
            break;
        }
        let line_cow = String::from_utf8_lossy(&raw_line);
        let line = line_cow.trim().trim_start_matches('\u{feff}');
        if line.is_empty() {
            continue;
        }

        // Explicitly ignore/strip dangerous or player-local directives.
        if line.starts_with("#EXTVLCOPT:") || line.starts_with("#KODIPROP:") {
            continue;
        }
        if line.starts_with("#EXTM3U") {
            continue;
        }
        if let Some(extinf_rest) = line.strip_prefix("#EXTINF:") {
            pending = Some(parse_extinf_line(extinf_rest));
            continue;
        }
        if let Some(grp_rest) = line.strip_prefix("#EXTGRP:") {
            if let Some(p) = pending.as_mut() {
                if p.group_title.is_none() {
                    let g = grp_rest.trim();
                    if !g.is_empty() {
                        p.group_title = Some(g.to_string());
                    }
                }
            }
            continue;
        }
        if line.starts_with('#') {
            continue;
        }

        let Some(meta) = pending.take() else {
            continue;
        };
        if !is_valid_http_stream_url(line) {
            continue;
        }

        if !filter_groups.is_empty() {
            let grp_lower = meta
                .group_title
                .as_deref()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            if !filter_groups.contains(&grp_lower) {
                continue;
            }
        }

        let display_name = if !meta.display_name.is_empty() {
            meta.display_name
        } else if let Some(tn) = meta.tvg_name.clone() {
            tn
        } else {
            format!("Channel {}", emitted + 1)
        };

        let container_ext = infer_container_ext(line);
        let mut external_id = derive_m3u_external_id(
            meta.tvg_id.as_deref(),
            &display_name,
            meta.group_title.as_deref(),
            line,
        );
        if !seen_ext_ids.insert(external_id.clone()) {
            // Disambiguate duplicate entries with URL hash suffix.
            let mut h = Sha256::new();
            h.update(external_id.as_bytes());
            h.update(b":");
            h.update(line.as_bytes());
            h.update((emitted as u64).to_be_bytes());
            external_id = format!("{}-{}", external_id, &hex::encode(h.finalize())[..8]);
            seen_ext_ids.insert(external_id.clone());
        }

        let entry = M3uEntry {
            external_id,
            display_name,
            stream_url: line.to_string(),
            tvg_id: meta.tvg_id,
            tvg_name: meta.tvg_name,
            tvg_logo: meta.tvg_logo,
            group_title: meta.group_title,
            tvg_chno: meta.tvg_chno,
            catchup: meta.catchup,
            catchup_days: meta.catchup_days,
            catchup_source: meta.catchup_source,
            container_ext,
        };

        on_entry(entry)?;
        emitted += 1;
        if emitted >= cap {
            break;
        }
    }

    Ok(emitted)
}

/// Sync an M3U source (either remote URL via SSRF-safe HTTP or local file path stored in Vault),
/// defaulting local root containment to `<data_dir>/imports`.
pub async fn sync_m3u_source(
    db: &Database,
    vault: &SecretVault,
    http: &HttpClientPool,
    data_dir: &Path,
    source: &LiveTvSourceRow,
) -> Result<SourceSyncSummary> {
    sync_m3u_source_with_allowed_roots(db, vault, http, data_dir, &[], source).await
}

/// Sync an M3U source while enforcing `allowed_local_roots` containment on local `file_path`s.
pub async fn sync_m3u_source_with_allowed_roots(
    db: &Database,
    vault: &SecretVault,
    http: &HttpClientPool,
    data_dir: &Path,
    allowed_local_roots: &[PathBuf],
    source: &LiveTvSourceRow,
) -> Result<SourceSyncSummary> {
    let started = Instant::now();
    let secret_key = source.vault_secret_key.as_deref().ok_or_else(|| {
        MonarrError::Config(format!(
            "source '{}' has no vault secret configured",
            source.id
        ))
    })?;

    let creds: SourceSecretPayload = load_source_secret(db, vault, secret_key)
        .await?
        .ok_or_else(|| {
            MonarrError::Config(format!(
                "source '{}' vault secret '{secret_key}' is empty",
                source.id
            ))
        })?;

    let (source_path, _guard) = if let Some(fp) = creds
        .file_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let fp_owned = fp.to_string();
        let data_dir_owned = data_dir.to_path_buf();
        let roots_owned = allowed_local_roots.to_vec();
        let contained = tokio::task::spawn_blocking(move || {
            validate_contained_local_source_path(&fp_owned, &data_dir_owned, &roots_owned)
        })
        .await
        .map_err(|e| MonarrError::Internal(format!("local path check panicked: {e}")))??;
        (contained, None)
    } else if let Some(url) = creds
        .url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let tmp_dir = data_dir.join("cache").join("m3u-tmp");
        tokio::fs::create_dir_all(&tmp_dir).await?;
        let tmp_path = tmp_dir.join(format!("m3u-{}.tmp", uuid::Uuid::new_v4().simple()));
        let guard = TempFileGuard(tmp_path.clone());

        let ua = source.user_agent.clone();
        let headers = creds.headers.clone();
        let policy = if source.allow_private_ip {
            IpScopePolicy::AllowPrivateButBlockMetadata
        } else {
            IpScopePolicy::PublicOnly
        };
        let mut resp = send_with_ssrf_redirects_with_policy(
            http,
            Method::GET,
            url,
            policy,
            true,
            MAX_SSRF_REDIRECT_HOPS,
            move |mut rb, is_same_origin| {
                if let Some(ref u) = ua {
                    if !u.trim().is_empty() {
                        rb = rb.header(reqwest::header::USER_AGENT, u.as_str());
                    }
                }
                if is_same_origin {
                    for (k, v) in &headers {
                        rb = rb.header(k.as_str(), v.as_str());
                    }
                }
                rb
            },
        )
        .await?;

        if !resp.status().is_success() {
            return Err(MonarrError::Network(format!(
                "M3U source '{}' returned HTTP {}",
                source.name,
                resp.status().as_u16()
            )));
        }

        let mut file = tokio::fs::File::create(&tmp_path).await?;
        let mut written: u64 = 0;
        loop {
            let chunk_opt = tokio::time::timeout(std::time::Duration::from_secs(30), resp.chunk())
                .await
                .map_err(|_| MonarrError::Network("M3U download stalled (idle timeout)".into()))?
                .map_err(|e| {
                    let msg = monarr_kernel::redact_error(&MonarrError::Network(e.to_string()));
                    MonarrError::Network(format!("M3U download error: {msg}"))
                })?;
            let Some(chunk) = chunk_opt else {
                break;
            };
            written = written.saturating_add(chunk.len() as u64);
            if written > MAX_M3U_DOWNLOAD_BYTES {
                return Err(MonarrError::Policy(format!(
                    "M3U playlist exceeds {MAX_M3U_DOWNLOAD_BYTES} byte safety cap"
                )));
            }
            file.write_all(&chunk).await?;
        }
        file.flush().await?;
        drop(file);
        (tmp_path, Some(guard))
    } else {
        return Err(MonarrError::Config(format!(
            "M3U source '{}' has neither url nor file_path configured",
            source.id
        )));
    };

    let sync_started_rfc3339 = Utc::now().to_rfc3339();
    let filter_groups = parse_filter_groups(&source.filter_groups_json);
    let max_cap = usize::try_from(source.max_streams_cap.max(1)).unwrap_or(25_000);
    let source_id = source.id.clone();
    let vault_clone = vault.clone();
    let seen_ts = sync_started_rfc3339.clone();

    // Stream parsed batches from spawn_blocking over a bounded channel to keep RAM O(1).
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<LiveTvStreamRow>>(4);
    let parse_handle = tokio::task::spawn_blocking(move || -> Result<usize> {
        let f = File::open(&source_path).map_err(|e| {
            MonarrError::Storage(format!(
                "failed opening M3U file '{}': {e}",
                source_path.display()
            ))
        })?;
        let reader = BufReader::with_capacity(64 * 1024, f);
        let mut batch: Vec<LiveTvStreamRow> = Vec::with_capacity(M3U_BATCH_SIZE);
        let count = parse_m3u_reader(reader, &filter_groups, max_cap, |entry| {
            let stream_id = deterministic_stream_id(&source_id, "live", &entry.external_id);
            let (ct, nonce, hint) =
                encrypt_livetv_stream_url(&vault_clone, &stream_id, &entry.stream_url)?;
            let catchup_meta = if entry.catchup.is_some()
                || entry.catchup_days.is_some()
                || entry.catchup_source.is_some()
            {
                Some(
                    json!({
                        "catchup": entry.catchup,
                        "catchup_days": entry.catchup_days,
                        "catchup_source": entry.catchup_source,
                    })
                    .to_string(),
                )
            } else {
                None
            };
            batch.push(LiveTvStreamRow {
                id: stream_id,
                source_id: source_id.clone(),
                external_id: entry.external_id,
                stream_kind: "live".into(),
                name: entry.display_name,
                tvg_id: entry.tvg_id,
                tvg_name: entry.tvg_name,
                tvg_logo_hint: entry.tvg_logo,
                group_title: entry.group_title,
                tvg_chno: entry.tvg_chno,
                container_ext: entry.container_ext,
                url_ciphertext: Some(ct),
                url_nonce: Some(nonce),
                url_display_hint: Some(hint),
                codec_hint_json: None,
                catchup_meta_json: catchup_meta,
                last_seen_at: seen_ts.clone(),
                stale: false,
                consecutive_failures: 0,
                cooldown_until: None,
                last_error: None,
            });
            if batch.len() >= M3U_BATCH_SIZE {
                let send_batch = std::mem::take(&mut batch);
                tx.blocking_send(send_batch).map_err(|_| {
                    MonarrError::Internal("M3U ingest consumer dropped early".into())
                })?;
            }
            Ok(())
        })?;
        if !batch.is_empty() {
            let _ = tx.blocking_send(batch);
        }
        // An error page or an empty file must not look like "the provider dropped every channel".
        // A playlist whose entries were all removed by the group filter is still a playlist.
        if count == 0 {
            let f = File::open(&source_path)?;
            if parse_m3u_reader(BufReader::new(f), &HashSet::new(), 1, |_| Ok(()))? == 0 {
                return Err(MonarrError::Parse(
                    "M3U reply contains no playlist entries; keeping the existing streams".into(),
                ));
            }
        }
        Ok(count)
    });

    let mut total_upserted = 0usize;
    while let Some(batch) = rx.recv().await {
        let len = batch.len();
        db.upsert_livetv_streams_batch(&batch).await?;
        total_upserted += len;
    }

    let parsed_count = parse_handle
        .await
        .map_err(|e| MonarrError::Internal(format!("M3U parser task panicked: {e}")))??;

    let marked_stale = db
        .mark_livetv_streams_stale_before(&source.id, "live", &sync_started_rfc3339)
        .await?;

    db.update_livetv_source_sync_status(
        &source.id,
        total_upserted as i64,
        Some("active".into()),
        None,
        None,
        None,
    )
    .await?;

    Ok(SourceSyncSummary {
        source_id: source.id.clone(),
        source_name: source.name.clone(),
        kind: source.kind.clone(),
        streams_synced: parsed_count,
        vod_synced: 0,
        series_synced: 0,
        marked_stale,
        account_status: Some("active".into()),
        account_expires_at: None,
        upstream_max_conns: None,
        duration_ms: started.elapsed().as_millis() as u64,
        warning: None,
    })
}

fn parse_extinf_line(rest: &str) -> PendingExtinf {
    let mut in_quotes: Option<char> = None;
    let mut split_idx: Option<usize> = None;
    for (idx, ch) in rest.char_indices() {
        match (in_quotes, ch) {
            (None, '"') | (None, '\'') => in_quotes = Some(ch),
            (Some(q), c) if q == c => in_quotes = None,
            (None, ',') => {
                split_idx = Some(idx);
                break;
            }
            _ => {}
        }
    }

    let (attr_part, display_name) = match split_idx {
        Some(idx) => (&rest[..idx], rest[idx + 1..].trim().to_string()),
        None => (rest, String::new()),
    };

    let mut parsed = PendingExtinf {
        display_name,
        ..Default::default()
    };

    let bytes = attr_part.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let token_start = i;
        while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'=' {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'=' {
            while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            continue;
        }
        let key = attr_part[token_start..i].trim().to_ascii_lowercase();
        i += 1; // skip '='
        if i >= bytes.len() {
            break;
        }
        let val = if bytes[i] == b'"' || bytes[i] == b'\'' {
            let quote = bytes[i];
            i += 1;
            let val_start = i;
            while i < bytes.len() && bytes[i] != quote {
                i += 1;
            }
            let v = &attr_part[val_start..i];
            if i < bytes.len() && bytes[i] == quote {
                i += 1;
            }
            unescape_attr(v)
        } else {
            let val_start = i;
            while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            unescape_attr(&attr_part[val_start..i])
        };

        let val_trimmed = val.trim();
        if val_trimmed.is_empty() {
            continue;
        }
        match key.as_str() {
            "tvg-id" => parsed.tvg_id = Some(val_trimmed.to_string()),
            "tvg-name" => parsed.tvg_name = Some(val_trimmed.to_string()),
            "tvg-logo" => {
                if is_valid_http_stream_url(val_trimmed) {
                    parsed.tvg_logo = Some(val_trimmed.to_string());
                }
            }
            "group-title" => parsed.group_title = Some(val_trimmed.to_string()),
            "tvg-chno" | "channel-number" | "chno" => {
                if let Ok(n) = val_trimmed.parse::<f64>() {
                    if n.is_finite() && n >= 0.0 {
                        parsed.tvg_chno = Some(n);
                    }
                }
            }
            "catchup" => parsed.catchup = Some(val_trimmed.to_string()),
            "catchup-days" => {
                parsed.catchup_days = val_trimmed.parse::<i64>().ok().filter(|d| *d >= 0);
            }
            "catchup-source" => parsed.catchup_source = Some(val_trimmed.to_string()),
            _ => {}
        }
    }

    parsed
}

pub fn is_valid_http_stream_url(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return false;
    }
    let Ok(url) = Url::parse(trimmed) else {
        return false;
    };
    matches!(url.scheme(), "http" | "https") && url.host_str().is_some_and(|h| !h.is_empty())
}

fn infer_container_ext(url: &str) -> Option<String> {
    let parsed = Url::parse(url).ok()?;
    let seg = parsed.path_segments()?.next_back()?;
    let (_, ext) = seg.rsplit_once('.')?;
    let lower = ext.to_ascii_lowercase();
    if matches!(lower.as_str(), "ts" | "m3u8" | "mp4" | "mkv" | "m4s") {
        Some(lower)
    } else {
        None
    }
}

fn derive_m3u_external_id(
    tvg_id: Option<&str>,
    display_name: &str,
    group_title: Option<&str>,
    raw_url: &str,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(tvg_id.unwrap_or("").as_bytes());
    hasher.update(b"|");
    hasher.update(display_name.as_bytes());
    hasher.update(b"|");
    hasher.update(group_title.unwrap_or("").as_bytes());
    hasher.update(b"|");
    // Hash path+host (not full secret query) if possible, else raw_url.
    if let Ok(u) = Url::parse(raw_url) {
        hasher.update(u.host_str().unwrap_or("").as_bytes());
        hasher.update(u.path().as_bytes());
    } else {
        hasher.update(raw_url.as_bytes());
    }
    format!("m3u-{}", &hex::encode(hasher.finalize())[..20])
}

fn unescape_attr(s: &str) -> String {
    s.replace("&quot;", "\"").replace("&amp;", "&")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_m3u_reader_rejects_oversized_single_line() {
        let huge = "A".repeat(MAX_M3U_LINE_BYTES + 128);
        let err = parse_m3u_reader(
            BufReader::new(Cursor::new(huge.as_bytes())),
            &HashSet::new(),
            100,
            |_| Ok(()),
        )
        .expect_err("newline-free line exceeding MAX_M3U_LINE_BYTES must fail");
        assert!(matches!(err, MonarrError::Parse(_)));
    }
}
