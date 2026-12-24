use crate::ingest::{
    deterministic_stream_id, encode_url_path_segment, load_source_secret, parse_filter_groups,
    sanitize_container_ext, SourceSecretPayload, SourceSyncSummary,
};
use chrono::{TimeZone, Utc};
use flate2::read::GzDecoder;
use monarr_core::{EventBus, MonarrError, MonarrEvent, Result, SecretVault};
use monarr_db::livetv::{LiveTvSourceRow, LiveTvStreamRow, LiveTvVodMappingRow};
use monarr_db::Database;
use monarr_kernel::{
    read_bounded_json, send_with_ssrf_redirects_with_policy, HttpClientPool, IpScopePolicy,
    MAX_SSRF_REDIRECT_HOPS,
};
use reqwest::Method;
use serde::de::{DeserializeSeed, SeqAccess, Visitor};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fmt;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::io::AsyncWriteExt;
use url::Url;
use uuid::Uuid;
use zeroize::Zeroizing;

pub const MAX_XTREAM_JSON_BYTES: usize = 32 * 1024 * 1024;
/// Hard download cap (`512 MiB`) for disk-spilled streaming Xtream JSON payloads.
pub const MAX_XC_STREAM_DOWNLOAD_BYTES: u64 = 512 * 1024 * 1024;
/// Hard decompressed cap (`512 MiB`) for gzip-encoded Xtream JSON payloads (zip-bomb protection).
pub const MAX_XC_DECOMPRESSED_BYTES: u64 = 512 * 1024 * 1024;
const XC_BATCH_SIZE: usize = 500;
const MAX_VOD_CATALOG_CAP: usize = 500_000;
const EXPIRY_ALERT_WINDOW_SECS: i64 = 7 * 86_400;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct XcCategoryEntry {
    pub category_id: String,
    pub category_name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct XcAccountSnapshot {
    pub auth_ok: bool,
    pub account_status: Option<String>,
    pub account_expires_at: Option<i64>,
    pub upstream_max_conns: Option<i64>,
    pub is_trial: bool,
    pub allowed_output_formats: Vec<String>,
}

struct TempFileGuard(PathBuf);

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Transiently assemble an Xtream Codes upstream dial URL in `Zeroizing<String>` from Vault
/// credentials (so XC credentials are NEVER stored in `livetv_streams.url_ciphertext`).
pub fn build_xc_stream_url(
    creds: &SourceSecretPayload,
    stream_kind: &str,
    external_id: &str,
    container_ext: Option<&str>,
) -> Result<Zeroizing<String>> {
    let base = creds
        .server_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| MonarrError::Config("xtream source missing server_url".into()))?
        .trim_end_matches('/');
    let user = creds
        .username
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| MonarrError::Config("xtream source missing username".into()))?;
    let pass = creds
        .password
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| MonarrError::Config("xtream source missing password".into()))?;

    let prefix = match stream_kind {
        "vod" | "movie" => "movie",
        "series" => "series",
        _ => "live",
    };
    let ext = sanitize_container_ext(container_ext, if prefix == "live" { "ts" } else { "mp4" });
    let enc_user = encode_url_path_segment(user);
    let enc_pass = encode_url_path_segment(pass);
    let enc_id = encode_url_path_segment(external_id);

    Ok(Zeroizing::new(format!(
        "{base}/{prefix}/{enc_user}/{enc_pass}/{enc_id}.{ext}"
    )))
}

/// Build an Xtream Codes `xmltv.php` EPG URL transiently in `Zeroizing<String>`.
pub fn build_xc_xmltv_url(creds: &SourceSecretPayload) -> Result<Zeroizing<String>> {
    let base = creds
        .server_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| MonarrError::Config("xtream source missing server_url".into()))?
        .trim_end_matches('/');
    let user = creds
        .username
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| MonarrError::Config("xtream source missing username".into()))?;
    let pass = creds
        .password
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| MonarrError::Config("xtream source missing password".into()))?;

    let mut url = Url::parse(&format!("{base}/xmltv.php"))
        .map_err(|e| MonarrError::Parse(format!("invalid xtream base url: {e}")))?;
    url.query_pairs_mut()
        .append_pair("username", user)
        .append_pair("password", pass);
    Ok(Zeroizing::new(url.to_string()))
}

/// Fetch account info and verify credentials against `player_api.php`.
pub async fn fetch_xc_account_info(
    http: &HttpClientPool,
    allow_private_ip: bool,
    user_agent: Option<&str>,
    creds: &SourceSecretPayload,
) -> Result<XcAccountSnapshot> {
    let info_json = fetch_xc_json_raw(http, allow_private_ip, user_agent, creds, &[]).await?;
    let user_info = info_json.get("user_info").unwrap_or(&Value::Null);
    let auth_ok = parse_json_i64(user_info.get("auth")).unwrap_or(0) == 1;
    let account_status = user_info
        .get("status")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let account_expires_at = parse_json_i64(user_info.get("exp_date")).filter(|v| *v > 0);
    let upstream_max_conns = parse_json_i64(user_info.get("max_connections")).filter(|v| *v > 0);
    let is_trial = parse_json_i64(user_info.get("is_trial")).unwrap_or(0) == 1;
    let allowed_output_formats = user_info
        .get("allowed_output_formats")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();

    Ok(XcAccountSnapshot {
        auth_ok,
        account_status,
        account_expires_at,
        upstream_max_conns,
        is_trial,
        allowed_output_formats,
    })
}

/// Fetch ordered category list (`get_live_categories`, `get_vod_categories`, `get_series_categories`).
pub async fn fetch_xc_categories_list(
    http: &HttpClientPool,
    allow_private_ip: bool,
    user_agent: Option<&str>,
    creds: &SourceSecretPayload,
    action: &str,
) -> Result<Vec<XcCategoryEntry>> {
    let val = fetch_xc_json_raw(
        http,
        allow_private_ip,
        user_agent,
        creds,
        &[("action", action)],
    )
    .await?;
    let mut out = Vec::new();
    if let Some(arr) = val.as_array() {
        for item in arr {
            if let (Some(cid), Some(name)) = (
                parse_json_string_id(item.get("category_id")),
                item.get("category_name").and_then(Value::as_str),
            ) {
                let trimmed = name.trim();
                if !trimmed.is_empty() {
                    out.push(XcCategoryEntry {
                        category_id: cid,
                        category_name: trimmed.to_string(),
                    });
                }
            }
        }
    }
    Ok(out)
}

/// Fetch `player_api.php?action=get_series_info&series_id=...` for lazy episode lookup.
pub async fn fetch_xc_series_info_json(
    http: &HttpClientPool,
    source: &LiveTvSourceRow,
    creds: &SourceSecretPayload,
    series_external_id: &str,
) -> Result<Value> {
    fetch_xc_json_raw(
        http,
        source.allow_private_ip,
        source.user_agent.as_deref(),
        creds,
        &[
            ("action", "get_series_info"),
            ("series_id", series_external_id),
        ],
    )
    .await
}

/// Sync an Xtream Codes provider source (`player_api.php` account telemetry + live + optional VOD/series).
/// Stores ZERO plaintext URLs (`url_ciphertext = NULL`) — dial URLs are assembled transiently
/// from `secrets_vault`.
pub async fn sync_xtream_source(
    db: &Database,
    vault: &SecretVault,
    http: &HttpClientPool,
    events: &EventBus,
    data_dir: &Path,
    source: &LiveTvSourceRow,
) -> Result<SourceSyncSummary> {
    sync_xtream_internal(
        db,
        vault,
        http,
        events,
        data_dir,
        source,
        source.sync_vod || source.sync_series,
    )
    .await
}

/// Sync only live channels from an Xtream Codes provider (used during fast interactive onboarding).
pub async fn sync_xtream_live_only(
    db: &Database,
    vault: &SecretVault,
    http: &HttpClientPool,
    events: &EventBus,
    data_dir: &Path,
    source: &LiveTvSourceRow,
) -> Result<SourceSyncSummary> {
    sync_xtream_internal(db, vault, http, events, data_dir, source, false).await
}

#[allow(clippy::too_many_arguments)]
async fn stream_xc_batched<T, F>(
    http: &HttpClientPool,
    data_dir: &Path,
    allow_private_ip: bool,
    user_agent: Option<&str>,
    creds: &SourceSecretPayload,
    action: &str,
    tmp_tag: &str,
    max_items: usize,
    tx: tokio::sync::mpsc::Sender<Vec<T>>,
    mut build_row: F,
) -> Result<usize>
where
    T: Send + 'static,
    F: FnMut(Value) -> Option<T> + Send + 'static,
{
    let buf: Arc<Mutex<Vec<T>>> = Arc::new(Mutex::new(Vec::with_capacity(XC_BATCH_SIZE)));
    let buf_cb = Arc::clone(&buf);
    let tx_cb = tx.clone();
    let mut emitted_rows = 0usize;
    let count = stream_xc_json_array(
        http,
        data_dir,
        allow_private_ip,
        user_agent,
        creds,
        action,
        tmp_tag,
        move |item| {
            if max_items > 0 && emitted_rows >= max_items {
                return Ok(false);
            }
            let Some(row) = build_row(item) else {
                return Ok(true);
            };
            emitted_rows += 1;
            let hit_cap = max_items > 0 && emitted_rows >= max_items;
            let mut to_send: Option<Vec<T>> = None;
            {
                let mut guard = buf_cb
                    .lock()
                    .map_err(|_| MonarrError::Internal("XC batch buffer poisoned".into()))?;
                guard.push(row);
                if guard.len() >= XC_BATCH_SIZE {
                    to_send = Some(std::mem::replace(
                        &mut *guard,
                        Vec::with_capacity(XC_BATCH_SIZE),
                    ));
                }
            }
            if let Some(batch) = to_send {
                tx_cb.blocking_send(batch).map_err(|_| {
                    MonarrError::Internal("XC stream batch consumer dropped".into())
                })?;
            }
            Ok(!hit_cap)
        },
    )
    .await?;

    let rem = buf
        .lock()
        .map(|mut g| std::mem::take(&mut *g))
        .unwrap_or_default();
    if !rem.is_empty() {
        let _ = tx.send(rem).await;
    }
    Ok(count)
}

async fn sync_xtream_internal(
    db: &Database,
    vault: &SecretVault,
    http: &HttpClientPool,
    events: &EventBus,
    data_dir: &Path,
    source: &LiveTvSourceRow,
    include_vod_and_series: bool,
) -> Result<SourceSyncSummary> {
    let started = Instant::now();
    let (creds, host_hint) = load_xc_creds(db, vault, source).await?;

    let acct = fetch_xc_account_info(
        http,
        source.allow_private_ip,
        source.user_agent.as_deref(),
        &creds,
    )
    .await?;
    if !acct.auth_ok {
        return Err(MonarrError::Policy(format!(
            "xtream provider '{}' rejected credentials (auth=0)",
            source.name
        )));
    }
    publish_account_alerts(
        events,
        source,
        acct.account_status.as_deref(),
        acct.account_expires_at,
    );

    let filter_groups = parse_filter_groups(&source.filter_groups_json);
    let max_cap = usize::try_from(source.max_streams_cap.max(1)).unwrap_or(100_000);
    let sync_started = Utc::now().to_rfc3339();
    let live_cats = fetch_xc_categories_map(http, source, &creds, "get_live_categories").await;
    // The group filter works on category names: without them it would drop every channel.
    let live_cats = if filter_groups.is_empty() {
        live_cats.unwrap_or_default()
    } else {
        live_cats?
    };

    let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<LiveTvStreamRow>>(4);
    let http_c = http.clone();
    let data_dir_c = data_dir.to_path_buf();
    let allow_priv = source.allow_private_ip;
    let ua = source.user_agent.clone();
    let creds_c = creds.clone();
    let source_id = source.id.clone();
    let host_c = host_hint.clone();
    let sync_ts = sync_started.clone();
    let default_fmt = match source
        .default_stream_format
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "hls" | "m3u8" => "m3u8".to_string(),
        other => sanitize_container_ext(Some(other), "ts"),
    };

    let stream_task = tokio::spawn(async move {
        stream_xc_batched(
            &http_c,
            &data_dir_c,
            allow_priv,
            ua.as_deref(),
            &creds_c,
            "get_live_streams",
            &source_id.clone(),
            max_cap,
            tx,
            move |item| {
                let ext_id = parse_json_string_id(item.get("stream_id"))?;
                let cat_id = parse_json_string_id(item.get("category_id"));
                let group_title = cat_id
                    .as_deref()
                    .and_then(|cid| live_cats.get(cid))
                    .cloned();
                if !filter_groups.is_empty() {
                    let gl = group_title
                        .as_deref()
                        .unwrap_or("")
                        .trim()
                        .to_ascii_lowercase();
                    if !filter_groups.contains(&gl) {
                        return None;
                    }
                }
                Some(build_xc_live_stream_row(
                    &source_id,
                    &host_c,
                    &sync_ts,
                    ext_id,
                    group_title,
                    &default_fmt,
                    &item,
                ))
            },
        )
        .await
    });

    let mut live_count = 0usize;
    while let Some(batch) = rx.recv().await {
        live_count += batch.len();
        db.upsert_livetv_streams_batch(&batch).await?;
    }
    let received = stream_task
        .await
        .map_err(|e| MonarrError::Internal(format!("XC live stream task panicked: {e}")))??;
    let marked_stale = if received == 0 {
        0
    } else {
        db.mark_livetv_streams_stale_before(&source.id, "live", &sync_started)
            .await?
    };

    let mut vod_synced = 0usize;
    let mut series_synced = 0usize;
    let mut warning: Option<String> = None;
    if include_vod_and_series {
        match sync_xtream_vod_and_series_streaming(
            db,
            http,
            data_dir,
            source,
            &creds,
            &host_hint,
            &sync_started,
        )
        .await
        {
            Ok((v, s, w)) => {
                vod_synced = v;
                series_synced = s;
                warning = w;
            }
            Err(e) => {
                warning = Some(monarr_kernel::redact_error(&e));
            }
        }
    }

    // Reported only now so an account without live channels still gets its VOD and series.
    if received == 0 {
        return Err(MonarrError::Parse(format!(
            "xtream provider '{}' returned no channel list; keeping the existing streams",
            source.name
        )));
    }

    db.update_livetv_source_sync_status(
        &source.id,
        live_count as i64,
        acct.account_status.clone(),
        acct.account_expires_at,
        acct.upstream_max_conns,
        warning.clone(),
    )
    .await?;

    Ok(SourceSyncSummary {
        source_id: source.id.clone(),
        source_name: source.name.clone(),
        kind: source.kind.clone(),
        streams_synced: live_count,
        vod_synced,
        series_synced,
        marked_stale,
        account_status: acct.account_status,
        account_expires_at: acct.account_expires_at,
        upstream_max_conns: acct.upstream_max_conns,
        duration_ms: started.elapsed().as_millis() as u64,
        warning,
    })
}

/// Sync VOD movies and Series from an Xtream Codes source into `livetv_streams` + `livetv_vod_mappings`
/// using O(1)-RAM disk-spilled JSON streaming and 500-row SQLite batches.
pub async fn sync_xtream_vod_and_series(
    db: &Database,
    vault: &SecretVault,
    http: &HttpClientPool,
    data_dir: &Path,
    source: &LiveTvSourceRow,
) -> Result<(usize, usize, Option<String>)> {
    let (creds, host_hint) = load_xc_creds(db, vault, source).await?;
    let now_rfc3339 = Utc::now().to_rfc3339();
    sync_xtream_vod_and_series_streaming(
        db,
        http,
        data_dir,
        source,
        &creds,
        &host_hint,
        &now_rfc3339,
    )
    .await
}

async fn sync_xtream_vod_and_series_streaming(
    db: &Database,
    http: &HttpClientPool,
    data_dir: &Path,
    source: &LiveTvSourceRow,
    creds: &SourceSecretPayload,
    host_hint: &str,
    now_rfc3339: &str,
) -> Result<(usize, usize, Option<String>)> {
    let mut warnings: Vec<String> = Vec::new();
    let mut vod_count = 0usize;
    let mut series_count = 0usize;

    if source.sync_vod {
        match sync_vod_kind_streaming(
            db,
            http,
            data_dir,
            source,
            creds,
            host_hint,
            now_rfc3339,
            false,
        )
        .await
        {
            Ok(n) => vod_count = n,
            Err(e) => warnings.push(format!("VOD sync: {}", monarr_kernel::redact_error(&e))),
        }
    }

    if source.sync_series {
        match sync_vod_kind_streaming(
            db,
            http,
            data_dir,
            source,
            creds,
            host_hint,
            now_rfc3339,
            true,
        )
        .await
        {
            Ok(n) => series_count = n,
            Err(e) => warnings.push(format!("Series sync: {}", monarr_kernel::redact_error(&e))),
        }
    }

    let warning = if warnings.is_empty() {
        None
    } else {
        Some(warnings.join("; "))
    };
    Ok((vod_count, series_count, warning))
}

#[allow(clippy::too_many_arguments)]
async fn sync_vod_kind_streaming(
    db: &Database,
    http: &HttpClientPool,
    data_dir: &Path,
    source: &LiveTvSourceRow,
    creds: &SourceSecretPayload,
    host_hint: &str,
    now_rfc3339: &str,
    is_series: bool,
) -> Result<usize> {
    let (cat_action, list_action, stream_kind, map_kind, id_prefix) = if is_series {
        (
            "get_series_categories",
            "get_series",
            "series",
            "series",
            "ser-",
        )
    } else {
        (
            "get_vod_categories",
            "get_vod_streams",
            "vod",
            "movie",
            "vod-",
        )
    };

    let cats = fetch_xc_categories_map(http, source, creds, cat_action).await;
    let filter_cats = parse_filter_groups(if is_series {
        &source.filter_series_categories_json
    } else {
        &source.filter_vod_categories_json
    });
    let cats = if filter_cats.is_empty() {
        cats.unwrap_or_default()
    } else {
        cats?
    };

    let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<(LiveTvStreamRow, LiveTvVodMappingRow)>>(4);
    let http_c = http.clone();
    let data_dir_c = data_dir.to_path_buf();
    let allow_priv = source.allow_private_ip;
    let ua = source.user_agent.clone();
    let creds_c = creds.clone();
    let source_id = source.id.clone();
    let host_c = host_hint.to_string();
    let ts_c = now_rfc3339.to_string();

    let task = tokio::spawn(async move {
        stream_xc_batched(
            &http_c,
            &data_dir_c,
            allow_priv,
            ua.as_deref(),
            &creds_c,
            list_action,
            &source_id.clone(),
            MAX_VOD_CATALOG_CAP,
            tx,
            move |item| {
                let ext_id = parse_json_string_id(item.get(if is_series {
                    "series_id"
                } else {
                    "stream_id"
                }))?;
                let cat_id = parse_json_string_id(item.get("category_id"));
                let cat_name = cat_id.as_deref().and_then(|c| cats.get(c)).cloned();
                if !filter_cats.is_empty() {
                    let cl = cat_name
                        .as_deref()
                        .unwrap_or("")
                        .trim()
                        .to_ascii_lowercase();
                    if !filter_cats.contains(&cl) {
                        return None;
                    }
                }
                let title = item
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(if is_series {
                        "Untitled Series"
                    } else {
                        "Untitled VOD"
                    })
                    .to_string();
                let ext = if is_series {
                    "mp4".to_string()
                } else {
                    sanitize_container_ext(
                        item.get("container_extension").and_then(Value::as_str),
                        "mp4",
                    )
                };
                let tmdb_id = parse_json_i64(item.get("tmdb")).filter(|v| *v > 0);
                let year = extract_year_from_title(&title);
                let stream_id = deterministic_stream_id(&source_id, stream_kind, &ext_id);
                let logo_key = if is_series { "cover" } else { "stream_icon" };
                let logo = item
                    .get(logo_key)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| s.starts_with("http://") || s.starts_with("https://"))
                    .map(str::to_string);
                let display_hint = if is_series {
                    format!("xtream://{host_c}/series/{ext_id}")
                } else {
                    format!("xtream://{host_c}/movie/{ext_id}.{ext}")
                };
                let meta = if is_series {
                    json!({
                        "cover": logo,
                        "plot": item.get("plot"),
                        "genre": item.get("genre"),
                        "rating": item.get("rating"),
                    })
                } else {
                    json!({
                        "stream_icon": logo,
                        "rating": item.get("rating"),
                        "added": item.get("added"),
                    })
                };

                let s_row = LiveTvStreamRow {
                    id: stream_id.clone(),
                    source_id: source_id.clone(),
                    external_id: ext_id.clone(),
                    stream_kind: stream_kind.into(),
                    name: title.clone(),
                    tvg_id: None,
                    tvg_name: None,
                    tvg_logo_hint: logo,
                    group_title: cat_name.clone(),
                    tvg_chno: None,
                    container_ext: Some(ext.clone()),
                    url_ciphertext: None,
                    url_nonce: None,
                    url_display_hint: Some(display_hint),
                    codec_hint_json: None,
                    catchup_meta_json: None,
                    last_seen_at: ts_c.clone(),
                    stale: false,
                    consecutive_failures: 0,
                    cooldown_until: None,
                    last_error: None,
                };
                let m_row = LiveTvVodMappingRow {
                    id: format!(
                        "{id_prefix}{}",
                        deterministic_stream_id(&source_id, map_kind, &ext_id)
                    ),
                    source_id: source_id.clone(),
                    stream_id: Some(stream_id),
                    vod_kind: map_kind.into(),
                    external_id: ext_id,
                    title,
                    year,
                    tmdb_id,
                    catalog_item_id: None,
                    category_name: cat_name,
                    container_ext: Some(ext),
                    metadata_json: meta.to_string(),
                    enabled: true,
                    created_at: ts_c.clone(),
                    updated_at: ts_c.clone(),
                };
                Some((s_row, m_row))
            },
        )
        .await
    });

    let mut total = 0usize;
    while let Some(pairs) = rx.recv().await {
        let mut s_batch = Vec::with_capacity(pairs.len());
        let mut m_batch = Vec::with_capacity(pairs.len());
        for (s, m) in pairs {
            s_batch.push(s);
            m_batch.push(m);
        }
        total += m_batch.len();
        db.upsert_livetv_streams_batch(&s_batch).await?;
        db.upsert_livetv_vod_mappings_batch(&m_batch).await?;
    }
    let received = task.await.map_err(|e| {
        MonarrError::Internal(format!("XC {stream_kind} sync task panicked: {e}"))
    })??;
    // Many providers have no VOD at all, so an empty list is only wrong when there was one before.
    if received == 0
        && db
            .list_livetv_vod_mappings(Some(&source.id), Some(map_kind), 1, 0)
            .await?
            .total
            > 0
    {
        return Err(MonarrError::Parse(
            "provider returned no item list; keeping the existing items".into(),
        ));
    }
    let _ = db
        .mark_livetv_streams_stale_before(&source.id, stream_kind, now_rfc3339)
        .await;
    Ok(total)
}

/// Download a potentially huge (`80+ MiB`) Xtream `player_api.php` JSON array to disk under
/// `<data_dir>/cache/xc-tmp/` and stream-parse it element-by-element in `O(1)` RAM.
#[allow(clippy::too_many_arguments)]
pub async fn stream_xc_json_array<F>(
    http: &HttpClientPool,
    data_dir: &Path,
    allow_private_ip: bool,
    user_agent: Option<&str>,
    creds: &SourceSecretPayload,
    action: &str,
    tmp_tag: &str,
    on_item: F,
) -> Result<usize>
where
    F: FnMut(Value) -> Result<bool> + Send + 'static,
{
    let url = build_xc_player_api_url(creds, &[("action", action)])?;
    let ua = user_agent.map(str::to_string);
    let headers = creds.headers.clone();
    let policy = if allow_private_ip {
        IpScopePolicy::AllowPrivateButBlockMetadata
    } else {
        IpScopePolicy::PublicOnly
    };
    let mut resp = send_with_ssrf_redirects_with_policy(
        http,
        Method::GET,
        url.as_str(),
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
            "xtream API action '{action}' returned HTTP {}",
            resp.status().as_u16()
        )));
    }

    let tmp_dir = data_dir.join("cache").join("xc-tmp");
    tokio::fs::create_dir_all(&tmp_dir).await?;
    let safe_tag: String = tmp_tag
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .take(32)
        .collect();
    let tmp_path = tmp_dir.join(format!(
        "{safe_tag}.{}.{}.json.tmp",
        action,
        Uuid::new_v4().simple()
    ));
    let _guard = TempFileGuard(tmp_path.clone());

    let mut file = tokio::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&tmp_path)
        .await?;
    let mut written: u64 = 0;
    loop {
        let chunk_opt = tokio::time::timeout(std::time::Duration::from_secs(30), resp.chunk())
            .await
            .map_err(|_| {
                MonarrError::Network(format!("xtream '{action}' download stalled (idle timeout)"))
            })?
            .map_err(|e| {
                let msg = monarr_kernel::redact_error(&MonarrError::Network(e.to_string()));
                MonarrError::Network(format!("xtream '{action}' stream read error: {msg}"))
            })?;
        let Some(chunk) = chunk_opt else {
            break;
        };
        written = written.saturating_add(chunk.len() as u64);
        if written > MAX_XC_STREAM_DOWNLOAD_BYTES {
            return Err(MonarrError::Policy(format!(
                "xtream '{action}' response exceeds {MAX_XC_STREAM_DOWNLOAD_BYTES} byte safety cap"
            )));
        }
        file.write_all(&chunk).await?;
    }
    file.flush().await?;
    drop(file);

    let parse_path = tmp_path.clone();
    tokio::task::spawn_blocking(move || stream_parse_json_array_file(&parse_path, on_item))
        .await
        .map_err(|e| MonarrError::Internal(format!("xtream streaming JSON parser panicked: {e}")))?
}

struct CappedReader<R> {
    inner: R,
    remaining: u64,
}

impl<R: Read> Read for CappedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.remaining == 0 {
            let mut probe = [0u8; 1];
            let extra = self.inner.read(&mut probe)?;
            if extra > 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "decompressed payload exceeds safety cap",
                ));
            }
            return Ok(0);
        }
        let max_len = (buf.len() as u64).min(self.remaining) as usize;
        let n = self.inner.read(&mut buf[..max_len])?;
        self.remaining = self.remaining.saturating_sub(n as u64);
        Ok(n)
    }
}

fn stream_parse_json_array_file<F>(path: &Path, on_item: F) -> Result<usize>
where
    F: FnMut(Value) -> Result<bool>,
{
    let mut file = File::open(path).map_err(|e| {
        MonarrError::Storage(format!(
            "failed opening XC temp file '{}': {e}",
            path.display()
        ))
    })?;
    let mut magic = [0u8; 2];
    let n = file.read(&mut magic)?;
    file.seek(SeekFrom::Start(0))?;

    if n == 2 && magic == [0x1f, 0x8b] {
        let capped = CappedReader {
            inner: GzDecoder::new(BufReader::new(file)),
            remaining: MAX_XC_DECOMPRESSED_BYTES,
        };
        let reader = BufReader::with_capacity(64 * 1024, capped);
        stream_parse_json_array_reader(reader, on_item)
    } else {
        let reader = BufReader::with_capacity(64 * 1024, file);
        stream_parse_json_array_reader(reader, on_item)
    }
}

pub(crate) fn stream_parse_json_array_reader<R, F>(mut reader: R, on_item: F) -> Result<usize>
where
    R: BufRead,
    F: FnMut(Value) -> Result<bool>,
{
    let mut first_byte: Option<u8> = None;
    loop {
        let buf = reader
            .fill_buf()
            .map_err(|e| MonarrError::Parse(format!("failed peeking XC JSON: {e}")))?;
        if buf.is_empty() {
            break;
        }
        let mut consumed = 0usize;
        for &b in buf {
            if b.is_ascii_whitespace() || b == 0xEF || b == 0xBB || b == 0xBF {
                consumed += 1;
            } else {
                first_byte = Some(b);
                break;
            }
        }
        reader.consume(consumed);
        if first_byte.is_some() || consumed == 0 {
            break;
        }
    }
    if first_byte != Some(b'[') {
        return Ok(0);
    }

    const EARLY_STOP_MARKER: &str = "__MONARR_XC_EARLY_STOP__";
    let parsed_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    struct ArrayStreamSeed<F>(F, Arc<std::sync::atomic::AtomicUsize>);

    impl<'de, F> DeserializeSeed<'de> for ArrayStreamSeed<F>
    where
        F: FnMut(Value) -> Result<bool>,
    {
        type Value = usize;

        fn deserialize<D>(self, deserializer: D) -> std::result::Result<usize, D::Error>
        where
            D: serde::Deserializer<'de>,
        {
            struct SeqVisitor<F>(F, Arc<std::sync::atomic::AtomicUsize>);

            impl<'de, F> Visitor<'de> for SeqVisitor<F>
            where
                F: FnMut(Value) -> Result<bool>,
            {
                type Value = usize;

                fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    f.write_str("a JSON array")
                }

                fn visit_seq<A>(mut self, mut seq: A) -> std::result::Result<usize, A::Error>
                where
                    A: SeqAccess<'de>,
                {
                    let mut count = 0usize;
                    while let Some(item) = seq.next_element::<Value>()? {
                        let keep_going = (self.0)(item).map_err(serde::de::Error::custom)?;
                        count += 1;
                        self.1.store(count, std::sync::atomic::Ordering::Relaxed);
                        if !keep_going {
                            return Err(serde::de::Error::custom(EARLY_STOP_MARKER));
                        }
                    }
                    Ok(count)
                }
            }

            deserializer.deserialize_seq(SeqVisitor(self.0, self.1))
        }
    }

    let mut de = serde_json::Deserializer::from_reader(reader);
    match ArrayStreamSeed(on_item, Arc::clone(&parsed_count)).deserialize(&mut de) {
        Ok(c) => Ok(c),
        Err(e) if e.to_string().contains(EARLY_STOP_MARKER) => {
            Ok(parsed_count.load(std::sync::atomic::Ordering::Relaxed))
        }
        Err(e) => Err(MonarrError::Parse(format!(
            "invalid xtream JSON array stream: {e}"
        ))),
    }
}

fn build_xc_live_stream_row(
    source_id: &str,
    host_hint: &str,
    sync_started: &str,
    ext_id: String,
    group_title: Option<String>,
    default_format: &str,
    item: &Value,
) -> LiveTvStreamRow {
    let name = item
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Unnamed Live")
        .to_string();
    let tvg_id = item
        .get("epg_channel_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let logo = item
        .get("stream_icon")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| s.starts_with("http://") || s.starts_with("https://"))
        .map(str::to_string);
    let tvg_chno = parse_json_i64(item.get("num")).map(|n| n as f64);
    let tv_archive = parse_json_i64(item.get("tv_archive")).unwrap_or(0);
    let tv_archive_days = parse_json_i64(item.get("tv_archive_duration")).unwrap_or(0);
    let catchup_meta = if tv_archive > 0 {
        Some(
            json!({
                "catchup": "xc",
                "catchup_days": tv_archive_days,
            })
            .to_string(),
        )
    } else {
        None
    };
    let stream_id = deterministic_stream_id(source_id, "live", &ext_id);
    LiveTvStreamRow {
        id: stream_id,
        source_id: source_id.to_string(),
        external_id: ext_id.clone(),
        stream_kind: "live".into(),
        name: name.clone(),
        tvg_id,
        tvg_name: Some(name),
        tvg_logo_hint: logo,
        group_title,
        tvg_chno,
        container_ext: Some(default_format.to_string()),
        url_ciphertext: None,
        url_nonce: None,
        url_display_hint: Some(format!(
            "xtream://{host_hint}/live/{ext_id}.{default_format}"
        )),
        codec_hint_json: None,
        catchup_meta_json: catchup_meta,
        last_seen_at: sync_started.to_string(),
        stale: false,
        consecutive_failures: 0,
        cooldown_until: None,
        last_error: None,
    }
}

async fn load_xc_creds(
    db: &Database,
    vault: &SecretVault,
    source: &LiveTvSourceRow,
) -> Result<(SourceSecretPayload, String)> {
    let secret_key = source.vault_secret_key.as_deref().ok_or_else(|| {
        MonarrError::Config(format!(
            "xtream source '{}' has no vault secret configured",
            source.id
        ))
    })?;
    let creds = load_source_secret(db, vault, secret_key)
        .await?
        .ok_or_else(|| {
            MonarrError::Config(format!(
                "xtream source '{}' vault secret '{secret_key}' is empty",
                source.id
            ))
        })?;
    let base_url = creds
        .server_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| MonarrError::Config("xtream source missing server_url".into()))?
        .trim_end_matches('/');
    let host_hint = Url::parse(base_url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_string))
        .unwrap_or_else(|| "xtream".into());
    Ok((creds, host_hint))
}

fn publish_account_alerts(
    events: &EventBus,
    source: &LiveTvSourceRow,
    account_status: Option<&str>,
    account_expires_at: Option<i64>,
) {
    let now_ts = Utc::now().timestamp();
    if let Some(status) = account_status {
        if !status.eq_ignore_ascii_case("active") {
            events.publish(MonarrEvent::LiveTvSourceAlert {
                source_id: source.id.clone(),
                source_name: source.name.clone(),
                alert_kind: "account_inactive".into(),
                detail: format!("Xtream account status is '{status}'"),
                expires_at: account_expires_at.and_then(|ts| Utc.timestamp_opt(ts, 0).single()),
                at: Utc::now(),
            });
        }
    }
    if let Some(exp_ts) = account_expires_at {
        if exp_ts <= now_ts {
            events.publish(MonarrEvent::LiveTvSourceAlert {
                source_id: source.id.clone(),
                source_name: source.name.clone(),
                alert_kind: "account_expired".into(),
                detail: "Xtream provider subscription has expired".into(),
                expires_at: Utc.timestamp_opt(exp_ts, 0).single(),
                at: Utc::now(),
            });
        } else if exp_ts - now_ts <= EXPIRY_ALERT_WINDOW_SECS {
            let days_left = ((exp_ts - now_ts) / 86_400).max(0);
            events.publish(MonarrEvent::LiveTvSourceAlert {
                source_id: source.id.clone(),
                source_name: source.name.clone(),
                alert_kind: "account_expiring".into(),
                detail: format!("Xtream provider subscription expires in {days_left} day(s)"),
                expires_at: Utc.timestamp_opt(exp_ts, 0).single(),
                at: Utc::now(),
            });
        }
    }
}

async fn fetch_xc_categories_map(
    http: &HttpClientPool,
    source: &LiveTvSourceRow,
    creds: &SourceSecretPayload,
    action: &str,
) -> Result<HashMap<String, String>> {
    let list = fetch_xc_categories_list(
        http,
        source.allow_private_ip,
        source.user_agent.as_deref(),
        creds,
        action,
    )
    .await?;
    Ok(list
        .into_iter()
        .map(|c| (c.category_id, c.category_name))
        .collect())
}

fn build_xc_player_api_url(
    creds: &SourceSecretPayload,
    extra_params: &[(&str, &str)],
) -> Result<Zeroizing<String>> {
    let base = creds
        .server_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| MonarrError::Config("xtream source missing server_url".into()))?
        .trim_end_matches('/');
    let user = creds
        .username
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| MonarrError::Config("xtream source missing username".into()))?;
    let pass = creds
        .password
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| MonarrError::Config("xtream source missing password".into()))?;

    let mut url = Url::parse(&format!("{base}/player_api.php"))
        .map_err(|e| MonarrError::Parse(format!("invalid xtream player_api url: {e}")))?;
    {
        let mut qp = url.query_pairs_mut();
        qp.append_pair("username", user)
            .append_pair("password", pass);
        for (k, v) in extra_params {
            qp.append_pair(k, v);
        }
    }
    Ok(Zeroizing::new(url.to_string()))
}

async fn fetch_xc_json_raw(
    http: &HttpClientPool,
    allow_private_ip: bool,
    user_agent: Option<&str>,
    creds: &SourceSecretPayload,
    extra_params: &[(&str, &str)],
) -> Result<Value> {
    let url = build_xc_player_api_url(creds, extra_params)?;
    let ua = user_agent.map(str::to_string);
    let headers = creds.headers.clone();
    let policy = if allow_private_ip {
        IpScopePolicy::AllowPrivateButBlockMetadata
    } else {
        IpScopePolicy::PublicOnly
    };
    let resp = send_with_ssrf_redirects_with_policy(
        http,
        Method::GET,
        url.as_str(),
        policy,
        false,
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
            "xtream API returned HTTP {}",
            resp.status().as_u16()
        )));
    }

    read_bounded_json::<Value>(resp, MAX_XTREAM_JSON_BYTES)
        .await
        .map_err(|e| MonarrError::Parse(format!("invalid xtream JSON response: {e}")))
}

pub fn extract_year_from_title(title: &str) -> Option<i64> {
    let trimmed = title.trim();
    let open = trimmed.rfind('(')?;
    let close = trimmed[open..].find(')')?;
    let inner = trimmed[open + 1..open + close].trim();
    if inner.len() == 4 && inner.bytes().all(|b| b.is_ascii_digit()) {
        let y = inner.parse::<i64>().ok()?;
        if (1900..=2100).contains(&y) {
            return Some(y);
        }
    }
    None
}

pub fn parse_json_i64(v: Option<&Value>) -> Option<i64> {
    let val = v?;
    if let Some(n) = val.as_i64() {
        return Some(n);
    }
    if let Some(u) = val.as_u64() {
        return i64::try_from(u).ok();
    }
    if let Some(s) = val.as_str() {
        return s.trim().parse::<i64>().ok();
    }
    None
}

pub fn parse_json_string_id(v: Option<&Value>) -> Option<String> {
    let val = v?;
    if let Some(s) = val.as_str() {
        let t = s.trim();
        if !t.is_empty() {
            return Some(t.to_string());
        }
    } else if let Some(n) = val.as_i64() {
        return Some(n.to_string());
    } else if let Some(u) = val.as_u64() {
        return Some(u.to_string());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn streaming_json_array_parser_handles_large_arrays_early_stop_and_empty_objects() {
        let arr_json = serde_json::to_string(
            &(0..50)
                .map(|i| json!({ "stream_id": i, "name": format!("Stream {i}") }))
                .collect::<Vec<_>>(),
        )
        .unwrap();

        let mut seen = Vec::new();
        let count = stream_parse_json_array_reader(
            BufReader::new(Cursor::new(arr_json.as_bytes())),
            |val| {
                seen.push(parse_json_i64(val.get("stream_id")).unwrap());
                Ok(seen.len() < 12)
            },
        )
        .unwrap();
        assert_eq!(count, 12);
        assert_eq!(seen, (0..12).collect::<Vec<_>>());

        let empty =
            stream_parse_json_array_reader(BufReader::new(Cursor::new(b"{}" as &[u8])), |_| {
                Ok(true)
            })
            .unwrap();
        assert_eq!(empty, 0);

        assert_eq!(extract_year_from_title("The Matrix (1999)"), Some(1999));
        assert_eq!(extract_year_from_title("No Year Here"), None);
    }
}
