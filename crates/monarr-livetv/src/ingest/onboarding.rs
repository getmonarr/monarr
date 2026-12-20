use crate::curation::{is_adult_group_name, slugify};
use crate::epg::matcher::apply_automatch;
use crate::epg::sync_epg_source_with_allowed_roots;
use crate::ingest::m3u::{
    parse_m3u_reader, validate_contained_local_source_path, MAX_M3U_DOWNLOAD_BYTES,
};
use crate::ingest::xtream::{
    fetch_xc_account_info, fetch_xc_categories_list, parse_json_i64, parse_json_string_id,
    stream_xc_json_array, sync_xtream_live_only, sync_xtream_vod_and_series,
};
use crate::ingest::{load_source_secret, parse_filter_groups, SourceSecretPayload};
use crate::LiveTvEngine;
use chrono::Utc;
use monarr_core::{MonarrError, MonarrEvent, Result};
use monarr_db::livetv::{
    LiveTvChannelGroupRow, LiveTvChannelProfileItemRow, LiveTvChannelProfileRow, LiveTvChannelRow,
    LiveTvChannelStreamRow, LiveTvEpgSourceRow, LiveTvSourceRow, LiveTvStreamFilter,
    LiveTvStreamRow,
};
use monarr_kernel::{send_with_ssrf_redirects_with_policy, IpScopePolicy, MAX_SSRF_REDIRECT_HOPS};
use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::BufReader;
use std::path::PathBuf;
use std::sync::{LazyLock, Mutex};
use tokio::io::AsyncWriteExt;
use url::Url;
use uuid::Uuid;

static ACTIVE_VOD_SYNCS: LazyLock<Mutex<HashSet<String>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

struct VodSyncGuard(String);

impl Drop for VodSyncGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = ACTIVE_VOD_SYNCS.lock() {
            guard.remove(&self.0);
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProbeCategoryInfo {
    pub category_id: String,
    pub name: String,
    pub count: usize,
    pub is_adult: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProbeProviderResponse {
    pub kind: String,
    pub source_id: Option<String>,
    pub account: Value,
    pub suggested_epg_kind: Option<String>,
    pub epg_url_hint: Option<String>,
    pub total_live_streams: usize,
    pub live_categories: Vec<ProbeCategoryInfo>,
    pub vod_categories: Vec<ProbeCategoryInfo>,
    pub series_categories: Vec<ProbeCategoryInfo>,
}

struct TempProbeFile(PathBuf);

impl Drop for TempProbeFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Probe any Xtream Codes or M3U/M3U8 provider (either an existing saved `source_id` or
/// ephemeral form credentials) without storing plaintext secrets outside Vault.
pub async fn probe_provider(engine: &LiveTvEngine, req: Value) -> Result<Value> {
    let existing_source_id = opt_str(req.get("source_id")).or_else(|| opt_str(req.get("id")));

    let (kind, allow_private_ip, user_agent, creds, resolved_source_id) =
        if let Some(sid) = existing_source_id {
            let src = engine.db().get_livetv_source(&sid).await?.ok_or_else(|| {
                MonarrError::NotFound(format!("Live TV source '{sid}' not found"))
            })?;
            let vk = src.vault_secret_key.as_deref().ok_or_else(|| {
                MonarrError::Config(format!("Live TV source '{sid}' has no vaulted credentials"))
            })?;
            let creds = load_source_secret(engine.db(), engine.vault(), vk)
                .await?
                .ok_or_else(|| {
                    MonarrError::Config(format!("Live TV source '{sid}' vault secret is empty"))
                })?;
            (
                src.kind,
                src.allow_private_ip,
                src.user_agent,
                creds,
                Some(sid),
            )
        } else {
            let kind = opt_str(req.get("kind"))
                .map(|s| s.to_ascii_lowercase())
                .unwrap_or_else(|| "xtream".into());
            let mut creds = SourceSecretPayload::default();
            if let Some(u) = opt_str(req.get("url")) {
                if kind == "xtream" {
                    creds.server_url = Some(u.clone());
                }
                creds.url = Some(u);
            }
            if let Some(su) = opt_str(req.get("server_url")) {
                creds.server_url = Some(su);
            }
            creds.username = opt_str(req.get("username"));
            creds.password = opt_str(req.get("password"));
            creds.file_path = opt_str(req.get("file_path"));
            let allow_priv = req
                .get("allow_private_ip")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let ua = opt_str(req.get("user_agent"));
            (kind, allow_priv, ua, creds, None)
        };

    match kind.as_str() {
        "xtream" => {
            probe_xtream(
                engine,
                resolved_source_id,
                allow_private_ip,
                user_agent.as_deref(),
                &creds,
            )
            .await
        }
        "m3u" => {
            probe_m3u(
                engine,
                resolved_source_id,
                allow_private_ip,
                user_agent.as_deref(),
                &creds,
            )
            .await
        }
        other => Err(MonarrError::Parse(format!(
            "probing is not supported for source kind '{other}'"
        ))),
    }
}

async fn probe_xtream(
    engine: &LiveTvEngine,
    source_id: Option<String>,
    allow_private_ip: bool,
    user_agent: Option<&str>,
    creds: &SourceSecretPayload,
) -> Result<Value> {
    let acct = fetch_xc_account_info(engine.http(), allow_private_ip, user_agent, creds).await?;
    if !acct.auth_ok {
        return Err(MonarrError::Policy(
            "Xtream provider rejected credentials (auth=0)".into(),
        ));
    }

    let live_cats = fetch_xc_categories_list(
        engine.http(),
        allow_private_ip,
        user_agent,
        creds,
        "get_live_categories",
    )
    .await
    .unwrap_or_default();
    let vod_cats = fetch_xc_categories_list(
        engine.http(),
        allow_private_ip,
        user_agent,
        creds,
        "get_vod_categories",
    )
    .await
    .unwrap_or_default();
    let series_cats = fetch_xc_categories_list(
        engine.http(),
        allow_private_ip,
        user_agent,
        creds,
        "get_series_categories",
    )
    .await
    .unwrap_or_default();

    // Stream live streams once in O(1) RAM to count streams per category and detect adult flags.
    let counts = std::sync::Arc::new(Mutex::new((
        HashMap::<String, usize>::new(),
        HashSet::<String>::new(),
        0usize,
    )));
    let counts_cb = std::sync::Arc::clone(&counts);
    stream_xc_json_array(
        engine.http(),
        engine.data_dir(),
        allow_private_ip,
        user_agent,
        creds,
        "get_live_streams",
        "probe",
        move |item| {
            let cid = parse_json_string_id(item.get("category_id")).unwrap_or_default();
            let is_ad = parse_json_i64(item.get("is_adult")).unwrap_or(0) > 0;
            if let Ok(mut guard) = counts_cb.lock() {
                *guard.0.entry(cid.clone()).or_insert(0) += 1;
                if is_ad && !cid.is_empty() {
                    guard.1.insert(cid);
                }
                guard.2 += 1;
            }
            Ok(true)
        },
    )
    .await?;

    let (cat_counts, adult_cat_ids, total_live_streams) = counts
        .lock()
        .map(|g| (g.0.clone(), g.1.clone(), g.2))
        .unwrap_or_default();

    let live_categories = live_cats
        .into_iter()
        .map(|c| {
            let cnt = cat_counts.get(&c.category_id).copied().unwrap_or(0);
            let is_adult =
                adult_cat_ids.contains(&c.category_id) || is_adult_group_name(&c.category_name);
            ProbeCategoryInfo {
                category_id: c.category_id,
                name: c.category_name,
                count: cnt,
                is_adult,
            }
        })
        .collect();

    let vod_categories = vod_cats
        .into_iter()
        .map(|c| {
            let is_adult = is_adult_group_name(&c.category_name);
            ProbeCategoryInfo {
                category_id: c.category_id,
                name: c.category_name,
                count: 0,
                is_adult,
            }
        })
        .collect();

    let series_categories = series_cats
        .into_iter()
        .map(|c| {
            let is_adult = is_adult_group_name(&c.category_name);
            ProbeCategoryInfo {
                category_id: c.category_id,
                name: c.category_name,
                count: 0,
                is_adult,
            }
        })
        .collect();

    let resp = ProbeProviderResponse {
        kind: "xtream".into(),
        source_id,
        account: json!({
            "status": acct.account_status,
            "expires_at": acct.account_expires_at,
            "upstream_max_conns": acct.upstream_max_conns,
            "is_trial": acct.is_trial,
            "allowed_output_formats": acct.allowed_output_formats,
        }),
        suggested_epg_kind: Some("xtream_epg".into()),
        epg_url_hint: None,
        total_live_streams,
        live_categories,
        vod_categories,
        series_categories,
    };
    serde_json::to_value(resp).map_err(|e| MonarrError::Internal(e.to_string()))
}

async fn probe_m3u(
    engine: &LiveTvEngine,
    source_id: Option<String>,
    allow_private_ip: bool,
    user_agent: Option<&str>,
    creds: &SourceSecretPayload,
) -> Result<Value> {
    let (path, _guard) = if let Some(fp) = creds
        .file_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let fp_owned = fp.to_string();
        let data_dir = engine.data_dir().clone();
        let roots = engine.config().allowed_local_roots.clone();
        let p = tokio::task::spawn_blocking(move || {
            validate_contained_local_source_path(&fp_owned, &data_dir, &roots)
        })
        .await
        .map_err(|e| MonarrError::Internal(format!("probe M3U path panicked: {e}")))??;
        (p, None)
    } else if let Some(url) = creds
        .url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let tmp_dir = engine.data_dir().join("cache").join("m3u-tmp");
        tokio::fs::create_dir_all(&tmp_dir).await?;
        let tmp_path = tmp_dir.join(format!("probe-{}.m3u.tmp", Uuid::new_v4().simple()));
        let guard = TempProbeFile(tmp_path.clone());
        let policy = if allow_private_ip {
            IpScopePolicy::AllowPrivateButBlockMetadata
        } else {
            IpScopePolicy::PublicOnly
        };
        let ua = user_agent.map(str::to_string);
        let headers = creds.headers.clone();
        let mut resp = send_with_ssrf_redirects_with_policy(
            engine.http(),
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
                "M3U URL returned HTTP {}",
                resp.status().as_u16()
            )));
        }
        let mut f = tokio::fs::File::create(&tmp_path).await?;
        let mut written = 0u64;
        loop {
            let chunk_opt = tokio::time::timeout(std::time::Duration::from_secs(30), resp.chunk())
                .await
                .map_err(|_| MonarrError::Network("M3U probe stalled (idle timeout)".into()))?
                .map_err(|e| {
                    let msg = monarr_kernel::redact_error(&MonarrError::Network(e.to_string()));
                    MonarrError::Network(format!("M3U probe read error: {msg}"))
                })?;
            let Some(chunk) = chunk_opt else {
                break;
            };
            written = written.saturating_add(chunk.len() as u64);
            if written > MAX_M3U_DOWNLOAD_BYTES {
                return Err(MonarrError::Policy(format!(
                    "M3U probe exceeds {MAX_M3U_DOWNLOAD_BYTES} byte limit"
                )));
            }
            f.write_all(&chunk).await?;
        }
        f.flush().await?;
        (tmp_path, Some(guard))
    } else {
        return Err(MonarrError::Config(
            "M3U probe requires either 'url' or 'file_path'".into(),
        ));
    };

    let (epg_url_hint, total_live_streams, cat_counts) = tokio::task::spawn_blocking(
        move || -> Result<(Option<String>, usize, BTreeMap<String, usize>)> {
            let mut f = File::open(&path)?;
            let mut first_buf = Vec::new();
            let mut peek_reader = BufReader::new(&mut f);
            let _ = crate::ingest::m3u::read_line_bounded(
                &mut peek_reader,
                &mut first_buf,
                crate::ingest::m3u::MAX_M3U_LINE_BYTES,
            );
            let first_line = String::from_utf8_lossy(&first_buf);
            let epg_hint =
                extract_url_tvg_attr(&first_line).map(|u| monarr_core::redact_url_secrets(&u));

            let f2 = File::open(&path)?;
            let reader = BufReader::with_capacity(64 * 1024, f2);
            let mut counts: BTreeMap<String, usize> = BTreeMap::new();
            let total = parse_m3u_reader(reader, &HashSet::new(), 100_000, |entry| {
                let g = entry.group_title.unwrap_or_else(|| "Uncategorized".into());
                *counts.entry(g).or_insert(0) += 1;
                Ok(())
            })?;
            Ok((epg_hint, total, counts))
        },
    )
    .await
    .map_err(|e| MonarrError::Internal(format!("M3U probe task panicked: {e}")))??;

    let live_categories = cat_counts
        .into_iter()
        .enumerate()
        .map(|(idx, (name, count))| ProbeCategoryInfo {
            category_id: format!("grp-{}", idx + 1),
            is_adult: is_adult_group_name(&name),
            name,
            count,
        })
        .collect();

    let resp = ProbeProviderResponse {
        kind: "m3u".into(),
        source_id,
        account: json!({
            "status": "Active",
            "expires_at": null,
            "upstream_max_conns": null,
            "is_trial": false,
            "allowed_output_formats": ["ts", "m3u8"],
        }),
        suggested_epg_kind: epg_url_hint.as_ref().map(|_| "xmltv_url".to_string()),
        epg_url_hint,
        total_live_streams,
        live_categories,
        vod_categories: Vec::new(),
        series_categories: Vec::new(),
    };
    serde_json::to_value(resp).map_err(|e| MonarrError::Internal(e.to_string()))
}

/// 1-click provider-agnostic onboarding:
/// saves/updates source -> syncs selected live groups -> creates groups/channels/bindings (honoring
/// Plex 480 cap when `create_plex_profile = true`) -> links/syncs EPG & runs auto-match -> creates
/// default HDHR profile & scoped client token -> optionally kicks off background VOD/Series sync.
pub async fn onboard_source(engine: &LiveTvEngine, req: Value) -> Result<Value> {
    // 1. Upsert source if credentials/name provided or look up existing source_id.
    let source_id = if let Some(sid) = opt_str(req.get("source_id")) {
        if req.get("url").is_some()
            || req.get("server_url").is_some()
            || req.get("username").is_some()
            || req.get("password").is_some()
            || req.get("name").is_some()
            || req.get("max_connections").is_some()
            || req.get("selected_live_categories").is_some()
            || req.get("filter_groups").is_some()
            || req.get("sync_vod").is_some()
            || req.get("sync_series").is_some()
        {
            let mut upsert_body = req.clone();
            if let Some(obj) = upsert_body.as_object_mut() {
                obj.insert("id".into(), Value::String(sid.clone()));
                if let Some(sel) = obj.remove("selected_live_categories") {
                    obj.insert("filter_groups".into(), sel);
                }
                if let Some(sel) = obj.remove("selected_vod_categories") {
                    obj.insert("filter_vod_categories".into(), sel);
                }
                if let Some(sel) = obj.remove("selected_series_categories") {
                    obj.insert("filter_series_categories".into(), sel);
                }
            }
            engine.livetv_upsert_source(upsert_body).await?;
        }
        sid
    } else {
        let mut upsert_body = req.clone();
        if let Some(obj) = upsert_body.as_object_mut() {
            if let Some(sel) = obj.remove("selected_live_categories") {
                obj.insert("filter_groups".into(), sel);
            }
            if let Some(sel) = obj.remove("selected_vod_categories") {
                obj.insert("filter_vod_categories".into(), sel);
            }
            if let Some(sel) = obj.remove("selected_series_categories") {
                obj.insert("filter_series_categories".into(), sel);
            }
        }
        let res = engine.livetv_upsert_source(upsert_body).await?;
        res["source"]["id"]
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| MonarrError::Internal("source upsert missing source.id".into()))?
    };

    let mut source = engine
        .db()
        .get_livetv_source(&source_id)
        .await?
        .ok_or_else(|| MonarrError::NotFound(format!("Live TV source '{source_id}' not found")))?;

    // 2. Sync live streams ONLY (fast even on 41k-channel providers).
    let live_summary = if source.kind.eq_ignore_ascii_case("xtream") {
        sync_xtream_live_only(
            engine.db(),
            engine.vault(),
            engine.http(),
            engine.events(),
            engine.data_dir(),
            &source,
        )
        .await?
    } else {
        crate::ingest::sync_source_with_allowed_roots(
            engine.db(),
            engine.vault(),
            engine.http(),
            engine.events(),
            engine.data_dir(),
            &engine.config().allowed_local_roots,
            &source,
        )
        .await?
    };

    // Reload source so upstream_max_conns / account telemetry are fresh, and match max_connections if default 1.
    if let Some(mut refreshed) = engine.db().get_livetv_source(&source_id).await? {
        if let Some(up_conns) = refreshed.upstream_max_conns {
            if refreshed.max_connections == 1
                && up_conns > 1
                && req.get("max_connections").is_none()
            {
                refreshed.max_connections = up_conns;
                refreshed.updated_at = Utc::now().to_rfc3339();
                engine.db().upsert_livetv_source(&refreshed).await?;
            }
        }
        source = refreshed;
    }

    // 3. Create curated groups, channels & stream bindings from synced live streams.
    let create_plex_profile = req
        .get("create_plex_profile")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let default_cap = if create_plex_profile { 480 } else { 5_000 };
    let max_channels_cap = req
        .get("max_channels_cap")
        .and_then(Value::as_u64)
        .map(|n| (n as usize).clamp(1, 50_000))
        .unwrap_or(default_cap);
    let create_channels = req
        .get("create_channels")
        .and_then(Value::as_bool)
        .unwrap_or(true);

    let (channels_created, channels_updated, channels_skipped_by_cap, curated_channel_ids) =
        if create_channels {
            curate_channels_for_source(engine, &source, max_channels_cap).await?
        } else {
            (0, 0, 0, Vec::new())
        };

    // 4. Create/reuse EPG source + sync EPG + run auto-match.
    let auto_create_epg = req
        .get("auto_create_epg")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let sync_epg_now = req
        .get("sync_epg_now")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let epg_url_in = opt_str(req.get("epg_url"));
    let mut epg_source_id: Option<String> = None;
    let mut epg_sync_val = Value::Null;
    let mut automatch_val = Value::Null;

    if auto_create_epg {
        let existing_epg = engine.db().list_livetv_epg_sources().await?;
        let target_epg = if source.kind.eq_ignore_ascii_case("xtream") {
            existing_epg.into_iter().find(|e| {
                e.kind == "xtream_epg" && e.source_id.as_deref() == Some(source.id.as_str())
            })
        } else if let Some(ref eu) = epg_url_in {
            let host = Url::parse(eu)
                .ok()
                .and_then(|u| u.host_str().map(str::to_string));
            existing_epg
                .into_iter()
                .find(|e| e.kind == "xmltv_url" && e.url_hint.as_deref() == host.as_deref())
        } else {
            None
        };

        let epg_row_opt: Option<LiveTvEpgSourceRow> = if let Some(ex) = target_epg {
            Some(ex)
        } else if source.kind.eq_ignore_ascii_case("xtream") {
            let created = engine
                .livetv_upsert_epg_source(json!({
                    "name": format!("{} XMLTV", source.name),
                    "kind": "xtream_epg",
                    "source_id": source.id,
                    "ingest_matched_only": true,
                    "allow_private_ip": source.allow_private_ip,
                    "enabled": true,
                }))
                .await?;
            if let Some(id) = created["epg_source"]["id"].as_str() {
                engine.db().get_livetv_epg_source(id).await?
            } else {
                None
            }
        } else if let Some(ref eu) = epg_url_in {
            let created = engine
                .livetv_upsert_epg_source(json!({
                    "name": format!("{} XMLTV", source.name),
                    "kind": "xmltv_url",
                    "url": eu,
                    "ingest_matched_only": true,
                    "allow_private_ip": source.allow_private_ip,
                    "enabled": true,
                }))
                .await?;
            if let Some(id) = created["epg_source"]["id"].as_str() {
                engine.db().get_livetv_epg_source(id).await?
            } else {
                None
            }
        } else {
            None
        };

        if let Some(epg_row) = epg_row_opt {
            epg_source_id = Some(epg_row.id.clone());
            if sync_epg_now {
                if let Ok(sum) = sync_epg_source_with_allowed_roots(
                    engine.db(),
                    engine.vault(),
                    engine.http(),
                    engine.admission(),
                    engine.memory(),
                    engine.events(),
                    engine.data_dir(),
                    &engine.config().allowed_local_roots,
                    &epg_row,
                    true,
                )
                .await
                {
                    epg_sync_val = serde_json::to_value(sum).unwrap_or(Value::Null);
                }
                let mut matched_count = 0usize;
                if let Ok(am) = apply_automatch(engine.db(), None, None, 0.86).await {
                    matched_count = am.applied;
                    automatch_val = serde_json::to_value(am).unwrap_or(Value::Null);
                }
                if matched_count > 0 && epg_row.ingest_matched_only {
                    // Re-sync with force=true so newly matched channels bypass ETag 304 and ingest programmes.
                    if let Ok(sum2) = sync_epg_source_with_allowed_roots(
                        engine.db(),
                        engine.vault(),
                        engine.http(),
                        engine.admission(),
                        engine.memory(),
                        engine.events(),
                        engine.data_dir(),
                        &engine.config().allowed_local_roots,
                        &epg_row,
                        true,
                    )
                    .await
                    {
                        epg_sync_val = serde_json::to_value(sum2).unwrap_or(Value::Null);
                    }
                }
            }
        }
    }

    // 5. Create/update default Plex HDHomeRun Channel Profile (<= 480 channels).
    let mut profile_id: Option<String> = None;
    if create_plex_profile && !curated_channel_ids.is_empty() {
        let profiles = engine.db().list_livetv_channel_profiles().await?;
        let prof_name = opt_str(req.get("plex_profile_name"))
            .unwrap_or_else(|| format!("{} Plex", source.name));
        let existing_prof = profiles
            .into_iter()
            .find(|p| p.is_hdhr_default || p.name.eq_ignore_ascii_case(&prof_name));
        let pid = existing_prof
            .as_ref()
            .map(|p| p.id.clone())
            .unwrap_or_else(|| format!("cp-{}", &Uuid::new_v4().simple().to_string()[..10]));
        let now = Utc::now().to_rfc3339();
        let prof_row = LiveTvChannelProfileRow {
            id: pid.clone(),
            name: existing_prof
                .as_ref()
                .map(|p| p.name.clone())
                .unwrap_or(prof_name),
            description: Some(format!(
                "Curated Plex HDHR lineup ({} ch)",
                curated_channel_ids.len()
            )),
            default_stream_profile_id: Some("direct".into()),
            hdhr_tuner_cap: Some(source.max_connections.max(1)),
            is_hdhr_default: true,
            created_at: existing_prof
                .as_ref()
                .map(|p| p.created_at.clone())
                .unwrap_or_else(|| now.clone()),
            updated_at: now,
        };
        engine.db().upsert_livetv_channel_profile(&prof_row).await?;
        let items: Vec<LiveTvChannelProfileItemRow> = curated_channel_ids
            .iter()
            .enumerate()
            .map(|(idx, cid)| LiveTvChannelProfileItemRow {
                profile_id: pid.clone(),
                channel_id: cid.clone(),
                custom_number: Some((idx + 1) as f64),
            })
            .collect();
        engine
            .db()
            .set_livetv_channel_profile_items(&pid, &items)
            .await?;
        profile_id = Some(pid);
    }

    // 6. Create/reuse scoped Client Token & return copyable Plex/M3U/XC URLs.
    let create_client_token = req
        .get("create_client_token")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let mut client_info = Value::Null;
    let mut endpoints_val = Value::Null;
    if create_client_token {
        let client_name = opt_str(req.get("client_name")).unwrap_or_else(|| "Plex DVR".to_string());
        let existing_clients = engine.db().list_livetv_client_tokens().await?;
        if let Some(ex) = existing_clients
            .into_iter()
            .find(|c| c.enabled && c.name.eq_ignore_ascii_case(&client_name))
        {
            if let Some(ref pid) = profile_id {
                let _ = engine
                    .livetv_upsert_client(json!({
                        "id": ex.id,
                        "profile_id": pid,
                        "max_concurrent_streams": source.max_connections.max(1),
                        "allow_hdhr": true,
                        "allow_xc": true,
                        "allow_m3u": true,
                    }))
                    .await;
            }
            endpoints_val = engine
                .livetv_endpoints_preview(Some(&ex.id), None)
                .await
                .unwrap_or(Value::Null);
            client_info = json!({
                "client_id": ex.id,
                "name": ex.name,
                "token_prefix": ex.token_prefix,
                "reused_existing": true,
            });
        } else {
            let created = engine
                .livetv_upsert_client(json!({
                    "name": client_name,
                    "profile_id": profile_id,
                    "stream_profile_id": "direct",
                    "max_concurrent_streams": source.max_connections.max(1),
                    "allow_hdhr": true,
                    "allow_xc": true,
                    "allow_m3u": true,
                    "allow_vod": true,
                }))
                .await?;
            let cid = created["client"]["id"].as_str().unwrap_or("").to_string();
            let raw_tok = created["token_once"].as_str().map(str::to_string);
            endpoints_val = engine
                .livetv_endpoints_preview(Some(&cid), None)
                .await
                .unwrap_or(Value::Null);
            client_info = json!({
                "client_id": cid,
                "name": created["client"]["name"],
                "token_once": raw_tok,
                "xc_username": created["xc_username"],
                "xc_password_once": created["xc_password_once"],
                "reused_existing": false,
            });
        }
    }

    // 7. Kick off background VOD/Series streaming catalog sync if enabled.
    let mut vod_sync_started = false;
    if source.kind.eq_ignore_ascii_case("xtream") && (source.sync_vod || source.sync_series) {
        vod_sync_started = spawn_background_vod_sync(engine, source);
    }

    Ok(json!({
        "source_id": source_id,
        "live_sync": live_summary,
        "channels_created": channels_created,
        "channels_updated": channels_updated,
        "channels_curated": curated_channel_ids.len(),
        "channels_skipped_by_cap": channels_skipped_by_cap,
        "plex_limit_warning": curated_channel_ids.len() > 480,
        "epg_source_id": epg_source_id,
        "epg_sync": epg_sync_val,
        "epg_automatch": automatch_val,
        "profile_id": profile_id,
        "client": client_info,
        "endpoints": endpoints_val,
        "vod_sync_started": vod_sync_started,
    }))
}

pub fn spawn_background_vod_sync(engine: &LiveTvEngine, source: LiveTvSourceRow) -> bool {
    {
        let Ok(mut guard) = ACTIVE_VOD_SYNCS.lock() else {
            return false;
        };
        if !guard.insert(source.id.clone()) {
            return false;
        }
    }
    let db = engine.db().clone();
    let vault = engine.vault().clone();
    let http = engine.http().clone();
    let events = engine.events().clone();
    let data_dir = engine.data_dir().clone();
    let shutdown = engine.dvr_tasks().child_token();
    tokio::spawn(async move {
        let _guard = VodSyncGuard(source.id.clone());
        let outcome = tokio::select! {
            _ = shutdown.cancelled() => {
                tracing::info!(source = %source.id, "background IPTV VOD & Series sync cancelled on shutdown");
                return;
            }
            res = sync_xtream_vod_and_series(&db, &vault, &http, &data_dir, &source) => res,
        };
        match outcome {
            Ok((vod, series, warn_opt)) => {
                tracing::info!(
                    source = %source.id,
                    vod_synced = vod,
                    series_synced = series,
                    warning = ?warn_opt,
                    "background IPTV VOD & Series catalog sync complete"
                );
                if let Some(w) = warn_opt {
                    events.publish(MonarrEvent::LiveTvSourceAlert {
                        source_id: source.id.clone(),
                        source_name: source.name.clone(),
                        alert_kind: "vod_sync_warning".into(),
                        detail: w,
                        expires_at: None,
                        at: Utc::now(),
                    });
                }
            }
            Err(e) => {
                let msg = monarr_kernel::redact_error(&e);
                tracing::warn!(source = %source.id, error = %msg, "background IPTV VOD & Series sync failed");
                events.publish(MonarrEvent::LiveTvSourceAlert {
                    source_id: source.id.clone(),
                    source_name: source.name.clone(),
                    alert_kind: "vod_sync_failed".into(),
                    detail: msg,
                    expires_at: None,
                    at: Utc::now(),
                });
            }
        }
    });
    true
}

async fn curate_channels_for_source(
    engine: &LiveTvEngine,
    source: &LiveTvSourceRow,
    max_channels_cap: usize,
) -> Result<(usize, usize, usize, Vec<String>)> {
    let db = engine.db();
    let now = Utc::now().to_rfc3339();
    let filter_groups = parse_filter_groups(&source.filter_groups_json);

    let existing_groups = db.list_livetv_channel_groups(true, true).await?;
    let mut next_xc_cat_id = existing_groups
        .iter()
        .filter_map(|g| g.xc_category_id)
        .max()
        .unwrap_or(0)
        + 1;
    let mut groups_by_lower: HashMap<String, LiveTvChannelGroupRow> = existing_groups
        .into_iter()
        .map(|g| (g.name.to_ascii_lowercase(), g))
        .collect();

    let existing_channels = db.list_livetv_channels_all().await?;
    let mut next_xc_stream_id = existing_channels
        .iter()
        .filter_map(|c| c.xc_stream_id)
        .max()
        .unwrap_or(0)
        + 1;
    let mut channels_by_slug: HashMap<String, LiveTvChannelRow> = existing_channels
        .iter()
        .map(|c| (c.slug.to_ascii_lowercase(), c.clone()))
        .collect();
    let mut next_chno = existing_channels
        .iter()
        .filter_map(|c| c.channel_number)
        .fold(0.0_f64, f64::max)
        .floor()
        + 1.0;

    let mut streams: Vec<LiveTvStreamRow> = Vec::new();
    let mut offset = 0usize;
    loop {
        let page = db
            .list_livetv_streams_page(LiveTvStreamFilter {
                source_id: Some(source.id.clone()),
                stream_kind: Some("live".to_string()),
                include_stale: false,
                limit: 500,
                offset,
                ..Default::default()
            })
            .await?;
        let fetched = page.items.len();
        streams.extend(page.items);
        offset += fetched;
        if fetched < 500 || streams.len() >= 100_000 {
            break;
        }
    }

    let mut created = 0usize;
    let mut updated = 0usize;
    let mut skipped_by_cap = 0usize;
    let mut curated_ids: Vec<String> = Vec::new();
    let mut seen_ch_ids: HashSet<String> = HashSet::new();

    for st in streams {
        if !filter_groups.is_empty() {
            let gl = st
                .group_title
                .as_deref()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            if !filter_groups.contains(&gl) {
                continue;
            }
        }

        let group_id = if let Some(ref gname) = st.group_title {
            let key = gname.trim().to_ascii_lowercase();
            if key.is_empty() {
                None
            } else if let Some(g) = groups_by_lower.get(&key) {
                Some(g.id.clone())
            } else {
                let row = LiveTvChannelGroupRow {
                    id: format!("grp-{}", Uuid::new_v4().simple()),
                    xc_category_id: Some(next_xc_cat_id),
                    name: gname.trim().to_string(),
                    sort_order: groups_by_lower.len() as i32,
                    hidden: false,
                    is_adult: is_adult_group_name(gname),
                    created_at: now.clone(),
                    updated_at: now.clone(),
                };
                next_xc_cat_id += 1;
                db.upsert_livetv_channel_group(&row).await?;
                let id = row.id.clone();
                groups_by_lower.insert(key, row);
                Some(id)
            }
        } else {
            None
        };

        let slug = slugify(&st.name);
        if let Some(ex) = channels_by_slug.get(&slug).cloned() {
            let mut bindings = db.list_livetv_channel_streams(&ex.id).await?;
            if !bindings.iter().any(|b| b.stream_id == st.id) {
                let next_pri = bindings.iter().map(|b| b.priority).max().unwrap_or(-1) + 1;
                bindings.push(LiveTvChannelStreamRow {
                    channel_id: ex.id.clone(),
                    stream_id: st.id.clone(),
                    priority: next_pri,
                    enabled: true,
                    profile_override_id: None,
                });
                db.set_livetv_channel_streams(&ex.id, &bindings).await?;
                updated += 1;
            }
            if seen_ch_ids.insert(ex.id.clone()) {
                if curated_ids.len() < max_channels_cap {
                    curated_ids.push(ex.id);
                } else {
                    skipped_by_cap += 1;
                }
            }
            continue;
        }

        if curated_ids.len() >= max_channels_cap {
            skipped_by_cap += 1;
            continue;
        }

        let ch_id = format!("ch-{}", &Uuid::new_v4().simple().to_string()[..12]);
        let chno = st.tvg_chno.filter(|n| *n > 0.0).unwrap_or_else(|| {
            let n = next_chno;
            next_chno += 1.0;
            n
        });
        let xc_sid = next_xc_stream_id;
        next_xc_stream_id += 1;
        let ch_row = LiveTvChannelRow {
            id: ch_id.clone(),
            xc_stream_id: Some(xc_sid),
            channel_number: Some(chno),
            name: st.name.clone(),
            slug: slug.clone(),
            group_id,
            logo_url_hint: st.tvg_logo_hint.clone(),
            logo_cache_key: None,
            epg_channel_id: None,
            epg_match_mode: "auto".into(),
            dummy_epg_block_mins: 240,
            timeshift_mins: 0,
            stream_profile_id: Some("direct".into()),
            is_hd: true,
            is_favorite: false,
            catchup_mode: None,
            catchup_days: 0,
            catchup_source_template: None,
            enabled: true,
            created_at: now.clone(),
            updated_at: now.clone(),
        };
        db.upsert_livetv_channel(&ch_row).await?;
        db.set_livetv_channel_streams(
            &ch_id,
            &[LiveTvChannelStreamRow {
                channel_id: ch_id.clone(),
                stream_id: st.id.clone(),
                priority: 0,
                enabled: true,
                profile_override_id: None,
            }],
        )
        .await?;
        channels_by_slug.insert(slug, ch_row);
        seen_ch_ids.insert(ch_id.clone());
        curated_ids.push(ch_id);
        created += 1;
    }

    Ok((created, updated, skipped_by_cap, curated_ids))
}

fn extract_url_tvg_attr(line: &str) -> Option<String> {
    for key in ["url-tvg=\"", "x-tvg-url=\"", "url-tvg='", "x-tvg-url='"] {
        if let Some(pos) = line.find(key) {
            let quote = key.chars().last().unwrap_or('"');
            let rest = &line[pos + key.len()..];
            if let Some(end) = rest.find(quote) {
                let candidate = rest[..end].split(',').next().unwrap_or("").trim();
                if candidate.starts_with("http://") || candidate.starts_with("https://") {
                    return Some(candidate.to_string());
                }
            }
        }
    }
    None
}

fn opt_str(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}
