use crate::epg::matcher::normalize_callsign;
use crate::epg::xmltv::{
    delete_unseen_programmes, deterministic_epg_channel_id, XmltvIngestOutcome,
};
use crate::ingest::{encode_url_path_segment, load_json_vault_secret};
use chrono::{DateTime, Utc};
use monarr_core::{MonarrError, Result, SecretVault};
use monarr_db::livetv::{LiveTvEpgChannelRow, LiveTvEpgProgrammeRow, LiveTvEpgSourceRow};
use monarr_db::Database;
use monarr_kernel::{
    read_bounded_json, send_with_ssrf_redirects_with_policy, HttpClientPool, IpScopePolicy,
    MAX_SSRF_REDIRECT_HOPS,
};
use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use zeroize::Zeroize;

pub const MAX_SD_JSON_BYTES: usize = 16 * 1024 * 1024;
const DEFAULT_SD_API_BASE: &str = "https://json.schedulesdirect.org/20141201";

/// Schedules Direct Vault secret payload stored under `livetv.epg.<id>`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SchedulesDirectSecret {
    pub username: String,
    /// Pre-hashed lowercase SHA-1 hex password (Schedules Direct requires SHA-1 of password).
    #[serde(default)]
    pub password_sha1: Option<String>,
    /// Optional raw password (if `password_sha1` is omitted, hashed locally in memory).
    #[serde(default)]
    pub password: Option<String>,
    /// Optional API base override (for testing against mock servers).
    #[serde(default)]
    pub api_base: Option<String>,
    /// Optional subset of lineup IDs; empty = sync all account lineups.
    #[serde(default)]
    pub lineups: Vec<String>,
}

impl Drop for SchedulesDirectSecret {
    fn drop(&mut self) {
        self.username.zeroize();
        if let Some(s) = &mut self.password_sha1 {
            s.zeroize();
        }
        if let Some(s) = &mut self.password {
            s.zeroize();
        }
    }
}

/// Sync EPG stations, schedules, and programme details from the Schedules Direct JSON API.
pub async fn sync_schedules_direct(
    db: &Database,
    vault: &SecretVault,
    http: &HttpClientPool,
    source: &LiveTvEpgSourceRow,
) -> Result<XmltvIngestOutcome> {
    let secret_key = source.vault_secret_key.as_deref().ok_or_else(|| {
        MonarrError::Config(format!(
            "Schedules Direct EPG source '{}' missing vault_secret_key",
            source.id
        ))
    })?;
    let creds: SchedulesDirectSecret = load_json_vault_secret(db, vault, secret_key)
        .await?
        .ok_or_else(|| {
            MonarrError::Config(format!(
                "Schedules Direct vault secret '{secret_key}' is empty"
            ))
        })?;

    let api_base = creds
        .api_base
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_SD_API_BASE)
        .trim_end_matches('/');

    let pw_hash = if let Some(h) = creds
        .password_sha1
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        h.to_ascii_lowercase()
    } else if let Some(raw) = creds.password.as_deref().filter(|s| !s.is_empty()) {
        // Schedules Direct API mandates SHA-1 hex password digest; compute using ring::digest::SHA1_FOR_LEGACY_USE_ONLY.
        let digest = ring::digest::digest(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY, raw.as_bytes());
        hex::encode(digest.as_ref())
    } else {
        return Err(MonarrError::Config(
            "Schedules Direct requires password or password_sha1 in Vault".into(),
        ));
    };

    // 1. Obtain session token
    let token_body = json!({
        "username": creds.username,
        "password": pw_hash,
    });
    let token_resp = sd_request(
        http,
        Method::POST,
        &format!("{api_base}/token"),
        None,
        Some(token_body),
        source.allow_private_ip,
    )
    .await?;
    let token = token_resp
        .get("token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            let msg = token_resp
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("authentication failed");
            MonarrError::Policy(format!("Schedules Direct token auth failed: {msg}"))
        })?
        .to_string();

    // 2. Discover lineups
    let lineup_ids: Vec<String> = if !creds.lineups.is_empty() {
        creds.lineups.clone()
    } else {
        let lineups_resp = sd_request(
            http,
            Method::GET,
            &format!("{api_base}/lineups"),
            Some(&token),
            None,
            source.allow_private_ip,
        )
        .await?;
        lineups_resp
            .get("lineups")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|l| l.get("lineup").and_then(Value::as_str).map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    };

    let matched_epg_ids: Option<HashSet<String>> = if source.ingest_matched_only {
        let channels = db.list_livetv_channels_all().await?;
        let mut ids = HashSet::new();
        for ch in channels {
            if let Some(eid) = ch.epg_channel_id {
                let trimmed = eid.trim();
                if !trimmed.is_empty() {
                    ids.insert(trimmed.to_string());
                }
            }
        }
        Some(ids)
    } else {
        None
    };

    // 3. Fetch stations from lineups
    let mut epg_channels: Vec<LiveTvEpgChannelRow> = Vec::new();
    let mut station_ids: Vec<String> = Vec::new();
    let mut listed: HashSet<String> = HashSet::new();
    for lineup in &lineup_ids {
        let encoded_lineup = encode_url_path_segment(lineup);
        let map_resp = sd_request(
            http,
            Method::GET,
            &format!("{api_base}/lineups/{encoded_lineup}"),
            Some(&token),
            None,
            source.allow_private_ip,
        )
        .await?;
        if let Some(stations) = map_resp.get("stations").and_then(Value::as_array) {
            for st in stations {
                let Some(sid) = st.get("stationID").and_then(Value::as_str) else {
                    continue;
                };
                let name = st
                    .get("name")
                    .or_else(|| st.get("callsign"))
                    .and_then(Value::as_str)
                    .unwrap_or(sid)
                    .trim()
                    .to_string();
                let logo = st
                    .get("logo")
                    .and_then(|l| l.get("URL"))
                    .and_then(Value::as_str)
                    .filter(|s| s.starts_with("http://") || s.starts_with("https://"))
                    .map(str::to_string);
                let ec_id = deterministic_epg_channel_id(&source.id, sid);
                // A station can be in several lineups.
                if !listed.insert(ec_id.clone()) {
                    continue;
                }
                // Every station is listed so channels can be matched to it; only matched ones
                // get schedules.
                if matched_epg_ids
                    .as_ref()
                    .is_none_or(|matched| matched.contains(&ec_id) || matched.contains(sid))
                {
                    station_ids.push(sid.to_string());
                }
                epg_channels.push(LiveTvEpgChannelRow {
                    id: ec_id,
                    epg_source_id: source.id.clone(),
                    xmltv_id: sid.to_string(),
                    display_name: name.clone(),
                    normalized_name: normalize_callsign(&name),
                    icon_url_hint: logo,
                });
            }
        }
    }

    let channels_seen = db.upsert_livetv_epg_channels_batch(&epg_channels).await?;

    // 4. Fetch schedules for stations (bounded chunks of 50 stations)
    let now_utc = Utc::now().timestamp();
    let past_cutoff = now_utc.saturating_sub(source.retention_past_hours.max(1) * 3600);
    let future_cutoff = now_utc.saturating_add(source.retention_future_hours.max(1) * 3600);

    let mut raw_airings: Vec<(String, String, i64, i64)> = Vec::new();
    let mut program_ids: Vec<String> = Vec::new();
    // Stations with a missing day or an unreadable airing: their old programmes must stay.
    let mut incomplete: HashSet<String> = HashSet::new();

    for chunk in station_ids.chunks(50) {
        let req_body: Value = Value::Array(
            chunk
                .iter()
                .map(|sid| json!({ "stationID": sid }))
                .collect(),
        );
        let sched_resp = sd_request(
            http,
            Method::POST,
            &format!("{api_base}/schedules"),
            Some(&token),
            Some(req_body),
            source.allow_private_ip,
        )
        .await?;
        if let Some(arr) = sched_resp.as_array() {
            for entry in arr {
                let Some(sid) = entry.get("stationID").and_then(Value::as_str) else {
                    continue;
                };
                let ec_id = deterministic_epg_channel_id(&source.id, sid);
                if let Some(progs) = entry.get("programs").and_then(Value::as_array) {
                    for p in progs {
                        let airing = p.get("programID").and_then(Value::as_str).zip(
                            p.get("airDateTime")
                                .and_then(Value::as_str)
                                .and_then(|s| DateTime::parse_from_rfc3339(s).ok()),
                        );
                        let Some((pid, dt)) = airing else {
                            incomplete.insert(ec_id.clone());
                            continue;
                        };
                        let start_utc = dt.timestamp();
                        let duration = p.get("duration").and_then(Value::as_i64).unwrap_or(1800);
                        let stop_utc = start_utc.saturating_add(duration.max(60));
                        if stop_utc > past_cutoff && start_utc < future_cutoff {
                            raw_airings.push((ec_id.clone(), pid.to_string(), start_utc, stop_utc));
                            program_ids.push(pid.to_string());
                        }
                    }
                } else {
                    incomplete.insert(ec_id);
                }
            }
        }
    }

    // 5. Fetch programme metadata in chunks of 200
    program_ids.sort();
    program_ids.dedup();
    type ProgramMeta = (String, Option<String>, Option<String>, Option<String>);
    let mut meta_map: HashMap<String, ProgramMeta> = HashMap::new();
    for chunk in program_ids.chunks(200) {
        let body = Value::Array(chunk.iter().map(|id| Value::String(id.clone())).collect());
        let resp = sd_request(
            http,
            Method::POST,
            &format!("{api_base}/programs"),
            Some(&token),
            Some(body),
            source.allow_private_ip,
        )
        .await?;
        if let Some(arr) = resp.as_array() {
            for item in arr {
                let Some(pid) = item.get("programID").and_then(Value::as_str) else {
                    continue;
                };
                let title = item
                    .get("titles")
                    .and_then(Value::as_array)
                    .and_then(|a| a.first())
                    .and_then(|t| t.get("title120"))
                    .and_then(Value::as_str)
                    .unwrap_or("Untitled")
                    .to_string();
                let subtitle = item
                    .get("episodeTitle150")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let desc = item
                    .get("descriptions")
                    .and_then(|d| d.get("description1000").or_else(|| d.get("description100")))
                    .and_then(Value::as_array)
                    .and_then(|a| a.first())
                    .and_then(|o| o.get("description"))
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let cat = item
                    .get("genres")
                    .and_then(Value::as_array)
                    .and_then(|a| a.first())
                    .and_then(Value::as_str)
                    .map(str::to_string);
                meta_map.insert(pid.to_string(), (title, subtitle, desc, cat));
            }
        }
    }

    let programmes: Vec<LiveTvEpgProgrammeRow> = raw_airings
        .into_iter()
        .map(|(ec_id, pid, start_utc, stop_utc)| {
            let (title, subtitle, description, category) = meta_map
                .get(&pid)
                .cloned()
                .unwrap_or_else(|| (pid.clone(), None, None, None));
            LiveTvEpgProgrammeRow {
                id: 0,
                epg_channel_id: ec_id,
                start_utc,
                stop_utc,
                title,
                subtitle,
                description,
                category,
                icon_url_hint: None,
                season_num: None,
                episode_num: None,
                catchup_id: None,
                flags: 0,
            }
        })
        .collect();

    let programmes_upserted = db.upsert_livetv_epg_programmes_chunked(&programmes).await?;
    let mut seen_starts: HashMap<String, HashSet<i64>> = HashMap::new();
    for p in programmes {
        if !incomplete.contains(&p.epg_channel_id) {
            seen_starts
                .entry(p.epg_channel_id)
                .or_default()
                .insert(p.start_utc);
        }
    }
    let mut pruned = db.prune_livetv_epg_programmes(past_cutoff).await?;
    pruned += delete_unseen_programmes(db, seen_starts, future_cutoff).await?;

    Ok(XmltvIngestOutcome {
        not_modified: false,
        etag: None,
        last_modified: None,
        channels_seen,
        programmes_upserted,
        pruned,
    })
}

async fn sd_request(
    http: &HttpClientPool,
    method: Method,
    url: &str,
    token: Option<&str>,
    body: Option<Value>,
    allow_private: bool,
) -> Result<Value> {
    let tok = token.map(str::to_string);
    let body_clone = body.clone();
    let policy = if allow_private {
        IpScopePolicy::AllowPrivateButBlockMetadata
    } else {
        IpScopePolicy::PublicOnly
    };
    let resp = send_with_ssrf_redirects_with_policy(
        http,
        method,
        url,
        policy,
        false,
        MAX_SSRF_REDIRECT_HOPS,
        move |mut rb, is_same_origin| {
            rb = rb.header(reqwest::header::USER_AGENT, "Monarr-LiveTV/1.0");
            if is_same_origin {
                if let Some(ref t) = tok {
                    rb = rb.header("token", t.as_str());
                }
                if let Some(ref b) = body_clone {
                    rb = rb.json(b);
                }
            }
            rb
        },
    )
    .await?;

    if !resp.status().is_success() {
        return Err(MonarrError::Network(format!(
            "Schedules Direct returned HTTP {}",
            resp.status().as_u16()
        )));
    }
    read_bounded_json::<Value>(resp, MAX_SD_JSON_BYTES)
        .await
        .map_err(|e| MonarrError::Parse(format!("Schedules Direct invalid JSON: {e}")))
}
