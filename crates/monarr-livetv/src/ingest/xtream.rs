use crate::ingest::{
    deterministic_stream_id, load_source_secret, parse_filter_groups, SourceSecretPayload,
    SourceSyncSummary,
};
use chrono::{TimeZone, Utc};
use monarr_core::{EventBus, MonarrError, MonarrEvent, Result, SecretVault};
use monarr_db::livetv::{LiveTvSourceRow, LiveTvStreamRow, LiveTvVodMappingRow};
use monarr_db::Database;
use monarr_kernel::{
    read_bounded_json, send_with_ssrf_redirects_with_policy, HttpClientPool, IpScopePolicy,
    MAX_SSRF_REDIRECT_HOPS,
};
use reqwest::Method;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::time::Instant;
use url::Url;
use zeroize::Zeroizing;

pub const MAX_XTREAM_JSON_BYTES: usize = 32 * 1024 * 1024;
const EXPIRY_ALERT_WINDOW_SECS: i64 = 7 * 86_400;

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
    let ext = container_ext
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(if prefix == "live" { "ts" } else { "mp4" });

    Ok(Zeroizing::new(format!(
        "{base}/{prefix}/{user}/{pass}/{external_id}.{ext}"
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

/// Sync an Xtream Codes provider source (`player_api.php` account telemetry + live/VOD/series).
/// Stores ZERO plaintext URLs (`url_ciphertext = NULL`) — dial URLs are assembled transiently
/// from `secrets_vault`.
pub async fn sync_xtream_source(
    db: &Database,
    vault: &SecretVault,
    http: &HttpClientPool,
    events: &EventBus,
    source: &LiveTvSourceRow,
) -> Result<SourceSyncSummary> {
    let started = Instant::now();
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

    // 1. Account info
    let info_json = fetch_xc_json(http, source, &creds, None).await?;
    let user_info = info_json.get("user_info").unwrap_or(&Value::Null);
    let auth_ok = parse_json_i64(user_info.get("auth")).unwrap_or(0) == 1;
    let account_status = user_info
        .get("status")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let account_expires_at = parse_json_i64(user_info.get("exp_date")).filter(|v| *v > 0);
    let upstream_max_conns = parse_json_i64(user_info.get("max_connections")).filter(|v| *v > 0);

    if !auth_ok {
        return Err(MonarrError::Policy(format!(
            "xtream provider '{}' rejected credentials (auth=0)",
            source.name
        )));
    }

    // Emit LiveTvSourceAlert on expired / expiring <=7d / non-active account status.
    let now_ts = Utc::now().timestamp();
    if let Some(status) = &account_status {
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

    let filter_groups = parse_filter_groups(&source.filter_groups_json);
    let max_cap = usize::try_from(source.max_streams_cap.max(1)).unwrap_or(25_000);
    let sync_started = Utc::now().to_rfc3339();

    // 2. Live categories & streams
    let live_cats = fetch_xc_categories(http, source, &creds, "get_live_categories")
        .await
        .unwrap_or_default();
    let live_raw = fetch_xc_json(http, source, &creds, Some("get_live_streams"))
        .await
        .unwrap_or(Value::Array(Vec::new()));
    let mut live_rows: Vec<LiveTvStreamRow> = Vec::new();
    if let Some(arr) = live_raw.as_array() {
        for item in arr {
            if live_rows.len() >= max_cap {
                break;
            }
            let Some(ext_id) = parse_json_string_id(item.get("stream_id")) else {
                continue;
            };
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
                    continue;
                }
            }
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
            let stream_id = deterministic_stream_id(&source.id, "live", &ext_id);
            live_rows.push(LiveTvStreamRow {
                id: stream_id,
                source_id: source.id.clone(),
                external_id: ext_id.clone(),
                stream_kind: "live".into(),
                name: name.clone(),
                tvg_id,
                tvg_name: Some(name),
                tvg_logo_hint: logo,
                group_title,
                tvg_chno,
                container_ext: Some("ts".into()),
                url_ciphertext: None, // XC never stores credentials in livetv_streams!
                url_nonce: None,
                url_display_hint: Some(format!("xtream://{host_hint}/live/{ext_id}.ts")),
                codec_hint_json: None,
                catchup_meta_json: catchup_meta,
                last_seen_at: sync_started.clone(),
                stale: false,
                consecutive_failures: 0,
                cooldown_until: None,
                last_error: None,
            });
        }
    }
    let live_count = live_rows.len();
    db.upsert_livetv_streams_batch(&live_rows).await?;
    let marked_stale = db
        .mark_livetv_streams_stale_before(&source.id, "live", &sync_started)
        .await?;

    // 3. P2 VOD movies & Series (best-effort; providers without VOD return empty array)
    let (vod_synced, series_synced) =
        sync_xtream_vod_and_series(db, http, source, &creds, &host_hint, &sync_started).await?;

    db.update_livetv_source_sync_status(
        &source.id,
        live_count as i64,
        account_status.clone(),
        account_expires_at,
        upstream_max_conns,
        None,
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
        account_status,
        account_expires_at,
        upstream_max_conns,
        duration_ms: started.elapsed().as_millis() as u64,
    })
}

/// Sync P2 VOD movies and series from an Xtream Codes source into `livetv_streams` + `livetv_vod_mappings`.
pub async fn sync_xtream_vod_and_series(
    db: &Database,
    http: &HttpClientPool,
    source: &LiveTvSourceRow,
    creds: &SourceSecretPayload,
    host_hint: &str,
    now_rfc3339: &str,
) -> Result<(usize, usize)> {
    let cap = usize::try_from(source.max_streams_cap.max(1)).unwrap_or(25_000);

    // Movies (VOD)
    let vod_cats = fetch_xc_categories(http, source, creds, "get_vod_categories")
        .await
        .unwrap_or_default();
    let vod_raw = fetch_xc_json(http, source, creds, Some("get_vod_streams"))
        .await
        .unwrap_or(Value::Array(Vec::new()));
    let mut vod_streams = Vec::new();
    let mut vod_mappings = Vec::new();
    if let Some(arr) = vod_raw.as_array() {
        for item in arr.iter().take(cap) {
            let Some(ext_id) = parse_json_string_id(item.get("stream_id")) else {
                continue;
            };
            let title = item
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("Untitled VOD")
                .to_string();
            let cat_id = parse_json_string_id(item.get("category_id"));
            let cat_name = cat_id.as_deref().and_then(|c| vod_cats.get(c)).cloned();
            let ext = item
                .get("container_extension")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("mp4")
                .to_string();
            let tmdb_id = parse_json_i64(item.get("tmdb")).filter(|v| *v > 0);
            let stream_id = deterministic_stream_id(&source.id, "vod", &ext_id);
            let logo = item
                .get("stream_icon")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| s.starts_with("http://") || s.starts_with("https://"))
                .map(str::to_string);

            vod_streams.push(LiveTvStreamRow {
                id: stream_id.clone(),
                source_id: source.id.clone(),
                external_id: ext_id.clone(),
                stream_kind: "vod".into(),
                name: title.clone(),
                tvg_id: None,
                tvg_name: None,
                tvg_logo_hint: logo.clone(),
                group_title: cat_name.clone(),
                tvg_chno: None,
                container_ext: Some(ext.clone()),
                url_ciphertext: None,
                url_nonce: None,
                url_display_hint: Some(format!("xtream://{host_hint}/movie/{ext_id}.{ext}")),
                codec_hint_json: None,
                catchup_meta_json: None,
                last_seen_at: now_rfc3339.to_string(),
                stale: false,
                consecutive_failures: 0,
                cooldown_until: None,
                last_error: None,
            });
            vod_mappings.push(LiveTvVodMappingRow {
                id: format!(
                    "vod-{}",
                    deterministic_stream_id(&source.id, "movie", &ext_id)
                ),
                source_id: source.id.clone(),
                stream_id: Some(stream_id),
                vod_kind: "movie".into(),
                external_id: ext_id,
                title,
                year: None,
                tmdb_id,
                catalog_item_id: None,
                category_name: cat_name,
                container_ext: Some(ext),
                metadata_json: json!({
                    "stream_icon": logo,
                    "rating": item.get("rating"),
                    "added": item.get("added"),
                })
                .to_string(),
                enabled: true,
                created_at: now_rfc3339.to_string(),
                updated_at: now_rfc3339.to_string(),
            });
        }
    }
    let vod_count = vod_mappings.len();
    db.upsert_livetv_streams_batch(&vod_streams).await?;
    db.upsert_livetv_vod_mappings_batch(&vod_mappings).await?;
    let _ = db
        .mark_livetv_streams_stale_before(&source.id, "vod", now_rfc3339)
        .await;

    // Series
    let series_cats = fetch_xc_categories(http, source, creds, "get_series_categories")
        .await
        .unwrap_or_default();
    let series_raw = fetch_xc_json(http, source, creds, Some("get_series"))
        .await
        .unwrap_or(Value::Array(Vec::new()));
    let mut series_streams = Vec::new();
    let mut series_mappings = Vec::new();
    if let Some(arr) = series_raw.as_array() {
        for item in arr.iter().take(cap) {
            let Some(ext_id) = parse_json_string_id(item.get("series_id")) else {
                continue;
            };
            let title = item
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("Untitled Series")
                .to_string();
            let cat_id = parse_json_string_id(item.get("category_id"));
            let cat_name = cat_id.as_deref().and_then(|c| series_cats.get(c)).cloned();
            let tmdb_id = parse_json_i64(item.get("tmdb")).filter(|v| *v > 0);
            let stream_id = deterministic_stream_id(&source.id, "series", &ext_id);
            let cover = item
                .get("cover")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| s.starts_with("http://") || s.starts_with("https://"))
                .map(str::to_string);

            series_streams.push(LiveTvStreamRow {
                id: stream_id.clone(),
                source_id: source.id.clone(),
                external_id: ext_id.clone(),
                stream_kind: "series".into(),
                name: title.clone(),
                tvg_id: None,
                tvg_name: None,
                tvg_logo_hint: cover.clone(),
                group_title: cat_name.clone(),
                tvg_chno: None,
                container_ext: Some("mp4".into()),
                url_ciphertext: None,
                url_nonce: None,
                url_display_hint: Some(format!("xtream://{host_hint}/series/{ext_id}")),
                codec_hint_json: None,
                catchup_meta_json: None,
                last_seen_at: now_rfc3339.to_string(),
                stale: false,
                consecutive_failures: 0,
                cooldown_until: None,
                last_error: None,
            });
            series_mappings.push(LiveTvVodMappingRow {
                id: format!(
                    "ser-{}",
                    deterministic_stream_id(&source.id, "series", &ext_id)
                ),
                source_id: source.id.clone(),
                stream_id: Some(stream_id),
                vod_kind: "series".into(),
                external_id: ext_id,
                title,
                year: None,
                tmdb_id,
                catalog_item_id: None,
                category_name: cat_name,
                container_ext: Some("mp4".into()),
                metadata_json: json!({
                    "cover": cover,
                    "plot": item.get("plot"),
                    "genre": item.get("genre"),
                    "rating": item.get("rating"),
                })
                .to_string(),
                enabled: true,
                created_at: now_rfc3339.to_string(),
                updated_at: now_rfc3339.to_string(),
            });
        }
    }
    let series_count = series_mappings.len();
    db.upsert_livetv_streams_batch(&series_streams).await?;
    db.upsert_livetv_vod_mappings_batch(&series_mappings)
        .await?;
    let _ = db
        .mark_livetv_streams_stale_before(&source.id, "series", now_rfc3339)
        .await;

    Ok((vod_count, series_count))
}

async fn fetch_xc_categories(
    http: &HttpClientPool,
    source: &LiveTvSourceRow,
    creds: &SourceSecretPayload,
    action: &str,
) -> Result<HashMap<String, String>> {
    let val = fetch_xc_json(http, source, creds, Some(action)).await?;
    let mut map = HashMap::new();
    if let Some(arr) = val.as_array() {
        for item in arr {
            if let (Some(cid), Some(name)) = (
                parse_json_string_id(item.get("category_id")),
                item.get("category_name").and_then(Value::as_str),
            ) {
                map.insert(cid, name.trim().to_string());
            }
        }
    }
    Ok(map)
}

async fn fetch_xc_json(
    http: &HttpClientPool,
    source: &LiveTvSourceRow,
    creds: &SourceSecretPayload,
    action: Option<&str>,
) -> Result<Value> {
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
        if let Some(act) = action {
            qp.append_pair("action", act);
        }
    }

    let ua = source.user_agent.clone();
    let headers = creds.headers.clone();
    let policy = if source.allow_private_ip {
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

fn parse_json_i64(v: Option<&Value>) -> Option<i64> {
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

fn parse_json_string_id(v: Option<&Value>) -> Option<String> {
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
