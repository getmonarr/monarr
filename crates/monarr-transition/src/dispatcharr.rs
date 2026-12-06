//! Dispatcharr (`:9191`) live API harvester, dry-run diff, Vault-sealed apply, and rollback.
//!
//! Strictly enforces zero plaintext secrets in `DiscoveredApp`, `HarvestedEcosystemData`,
//! `TransitionPlan`, `transition_sessions`, `transition_snapshots`, and SQLite rows:
//! ALL M3U URLs, Xtream Codes credentials, EPG URLs/tokens, and Dispatcharr auth tokens
//! are routed exclusively into `HarvestOutput.secrets` and sealed via `SecretVault`.

use crate::harvesters::HarvestOutput;
use crate::plan::build_transition_plan;
use crate::topology::analyze_topology;
use crate::types::{
    AuthHarvestStatus, DiscoveredApp, DiscoveryReport, HarvestedLiveTvChannel,
    HarvestedLiveTvEpgSource, HarvestedLiveTvGroup, HarvestedLiveTvSource, HarvestedSecretEntry,
    TransitionPhase, UpstreamAppKind,
};
use chrono::Utc;
use monarr_core::{redact_url_secrets, MonarrError, Result, SecretString, SecretVault};
use monarr_db::livetv::{
    LiveTvChannelGroupRow, LiveTvChannelRow, LiveTvEpgSourceRow, LiveTvSourceRow,
};
use monarr_db::{Database, TransitionSessionRow, TransitionSnapshotRow};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::time::Duration;
use url::Url;
use uuid::Uuid;

/// Credentials for authenticating against a running Dispatcharr (`:9191`) instance.
/// Intentionally does NOT derive `Serialize` or `Debug` with plaintext output.
pub struct DispatcharrCredentials {
    pub username: Option<String>,
    pub password: Option<SecretString>,
    pub bearer_token: Option<SecretString>,
}

impl DispatcharrCredentials {
    pub fn username_password(username: impl Into<String>, password: impl Into<String>) -> Self {
        Self {
            username: Some(username.into()),
            password: Some(SecretString::new(password.into())),
            bearer_token: None,
        }
    }

    pub fn bearer(token: impl Into<String>) -> Self {
        Self {
            username: None,
            password: None,
            bearer_token: Some(SecretString::new(token.into())),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DispatcharrImportDiff {
    pub sources_to_add: usize,
    pub sources_to_update: usize,
    pub groups_to_add: usize,
    pub groups_to_update: usize,
    pub channels_to_add: usize,
    pub channels_to_update: usize,
    pub epg_sources_to_add: usize,
    pub epg_sources_to_update: usize,
    pub secrets_to_seal: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DispatcharrImportOutcome {
    pub dry_run: bool,
    pub applied: bool,
    pub session_id: String,
    pub snapshot_id: Option<String>,
    pub diff: DispatcharrImportDiff,
    pub sealed_vault_keys: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DispatcharrRollbackOutcome {
    pub snapshot_id: String,
    pub restored_sources: usize,
    pub restored_groups: usize,
    pub restored_channels: usize,
    pub restored_epg_sources: usize,
    pub removed_vault_keys: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DispatcharrRollbackSnapshot {
    kind: String,
    pre_sources: Vec<LiveTvSourceRow>,
    pre_groups: Vec<LiveTvChannelGroupRow>,
    pre_channels: Vec<LiveTvChannelRow>,
    pre_epg_sources: Vec<LiveTvEpgSourceRow>,
    added_source_ids: Vec<String>,
    added_group_ids: Vec<String>,
    added_channel_ids: Vec<String>,
    added_epg_source_ids: Vec<String>,
    added_vault_keys: Vec<String>,
}

fn sanitize_fragment(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_dash = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() {
        "item".to_string()
    } else {
        trimmed.to_string()
    }
}

fn safe_host_hint(raw_url: &str) -> Option<String> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(parsed) = Url::parse(trimmed) {
        if let Some(host) = parsed.host_str() {
            let mut out = format!("{}://{}", parsed.scheme(), host);
            if let Some(port) = parsed.port() {
                out.push_str(&format!(":{port}"));
            }
            return Some(out);
        }
    }
    Some(redact_url_secrets(trimmed))
}

fn unwrap_drf_list(val: &Value) -> Vec<Value> {
    if let Some(arr) = val.as_array() {
        return arr.clone();
    }
    if let Some(arr) = val.get("results").and_then(Value::as_array) {
        return arr.clone();
    }
    Vec::new()
}

fn value_id_string(v: &Value) -> Option<String> {
    if let Some(s) = v.as_str() {
        let t = s.trim();
        if !t.is_empty() {
            return Some(t.to_string());
        }
    } else if let Some(n) = v.as_i64() {
        return Some(n.to_string());
    } else if let Some(n) = v.as_u64() {
        return Some(n.to_string());
    }
    None
}

fn push_dispatcharr_secret(
    out: &mut HarvestOutput,
    app: &mut DiscoveredApp,
    vault_key: String,
    label: String,
    field: &str,
    plaintext: &str,
) {
    let trimmed = plaintext.trim();
    if trimmed.is_empty() {
        return;
    }
    if !app.vault_slots.contains(&vault_key) {
        app.vault_slots.push(vault_key.clone());
    }
    if !out.secrets.iter().any(|s| s.vault_key == vault_key) {
        out.secrets.push(HarvestedSecretEntry {
            vault_key,
            label,
            app_id: app.id.clone(),
            field: field.to_string(),
            value: SecretString::new(trimmed.to_string()),
        });
    }
}

/// Harvest M3U/Xtream accounts, channel groups, channels, and EPG sources from a running
/// Dispatcharr (`:9191`) instance via its REST API.
///
/// Every M3U URL, Xtream password/credentials blob, EPG URL/token, and Dispatcharr auth token
/// is routed strictly into `HarvestOutput.secrets` (never plaintext in `ecosystem` or `app`).
pub async fn harvest_dispatcharr_api(
    base_url: &str,
    creds: Option<&DispatcharrCredentials>,
    app: &mut DiscoveredApp,
) -> Result<HarvestOutput> {
    let base = base_url.trim().trim_end_matches('/');
    let parsed = Url::parse(base)
        .map_err(|e| MonarrError::Config(format!("invalid Dispatcharr URL: {e}")))?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err(MonarrError::Config(
            "Dispatcharr URL must use http:// or https:// with a valid host".into(),
        ));
    }

    let client = Client::builder()
        .user_agent("Monarr-Transition/0.1.0")
        .timeout(Duration::from_secs(15))
        .build()
        .map_err(|e| MonarrError::Network(e.to_string()))?;

    let mut out = HarvestOutput::default();
    let mut bearer: Option<SecretString> = None;

    if let Some(c) = creds {
        if let Some(ref tok) = c.bearer_token {
            bearer = Some(tok.clone());
            push_dispatcharr_secret(
                &mut out,
                app,
                format!("dispatcharr.{}.bearer_token", sanitize_fragment(&app.id)),
                format!("{} API Token", app.name),
                "bearer_token",
                tok.expose_secret(),
            );
        } else if let (Some(ref user), Some(ref pass)) = (&c.username, &c.password) {
            app.username = Some(user.clone());
            push_dispatcharr_secret(
                &mut out,
                app,
                format!("dispatcharr.{}.password", sanitize_fragment(&app.id)),
                format!("{} Password", app.name),
                "password",
                pass.expose_secret(),
            );
            let token_url = format!("{base}/api/accounts/token/");
            let resp = client
                .post(&token_url)
                .json(&json!({
                    "username": user,
                    "password": pass.expose_secret(),
                }))
                .send()
                .await
                .map_err(|e| {
                    MonarrError::Network(format!("dispatcharr token request failed: {e}"))
                })?;
            if !resp.status().is_success() {
                return Err(MonarrError::Policy(format!(
                    "dispatcharr authentication rejected (HTTP {})",
                    resp.status().as_u16()
                )));
            }
            let body: Value = resp
                .json()
                .await
                .map_err(|e| MonarrError::Parse(format!("invalid dispatcharr token JSON: {e}")))?;
            let access = body
                .get("access")
                .or_else(|| body.get("token"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    MonarrError::Parse("dispatcharr token response missing 'access' token".into())
                })?;
            bearer = Some(SecretString::new(access.to_string()));
            if let Some(refresh) = body
                .get("refresh")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                push_dispatcharr_secret(
                    &mut out,
                    app,
                    format!("dispatcharr.{}.refresh_token", sanitize_fragment(&app.id)),
                    format!("{} Refresh Token", app.name),
                    "refresh_token",
                    refresh,
                );
            }
        }
    }

    let get_json = |path: &str| {
        let client = client.clone();
        let path_owned = path.to_string();
        let url = format!("{base}{path_owned}");
        let auth_hdr = bearer
            .as_ref()
            .map(|b| format!("Bearer {}", b.expose_secret()));
        async move {
            let mut req = client.get(&url).header("Accept", "application/json");
            if let Some(ref h) = auth_hdr {
                req = req.header("Authorization", h);
            }
            let resp = req.send().await.map_err(|e| {
                MonarrError::Network(format!("dispatcharr GET {path_owned} failed: {e}"))
            })?;
            if !resp.status().is_success() {
                return Err(MonarrError::Network(format!(
                    "dispatcharr GET {path_owned} returned HTTP {}",
                    resp.status().as_u16()
                )));
            }
            resp.json::<Value>().await.map_err(|e| {
                MonarrError::Parse(format!("invalid JSON from dispatcharr {path_owned}: {e}"))
            })
        }
    };

    // 1. M3U / Xtream Codes accounts (`/api/m3u/accounts/`)
    let accounts_val = get_json("/api/m3u/accounts/").await?;
    for (idx, item) in unwrap_drf_list(&accounts_val).into_iter().enumerate() {
        let raw_id = item
            .get("id")
            .and_then(value_id_string)
            .unwrap_or_else(|| format!("{}", idx + 1));
        let source_id = format!("dispatcharr-src-{}", sanitize_fragment(&raw_id));
        let name = item
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Dispatcharr Source")
            .to_string();
        let acct_type = item
            .get("account_type")
            .or_else(|| item.get("kind"))
            .and_then(Value::as_str)
            .unwrap_or("M3U")
            .to_ascii_lowercase();
        let server_url = item
            .get("server_url")
            .or_else(|| item.get("m3u_url"))
            .or_else(|| item.get("url"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let xc_user = item
            .get("username")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let xc_pass = item
            .get("password")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let is_xc = acct_type == "xc" || acct_type == "xtream" || xc_pass.is_some();
        let kind = if is_xc { "xtream" } else { "m3u" }.to_string();

        let vault_key = format!("livetv.source.{source_id}");
        let mut secret_payload = serde_json::Map::new();
        if let Some(ref u) = server_url {
            if is_xc {
                secret_payload.insert("server_url".into(), Value::String(u.clone()));
            } else {
                secret_payload.insert("m3u_url".into(), Value::String(u.clone()));
            }
        }
        if let Some(ref u) = xc_user {
            secret_payload.insert("username".into(), Value::String(u.clone()));
        }
        if let Some(ref p) = xc_pass {
            secret_payload.insert("password".into(), Value::String(p.clone()));
        }
        if let Some(headers) = item
            .get("custom_properties")
            .or_else(|| item.get("headers"))
        {
            if !headers.is_null() {
                secret_payload.insert("headers".into(), headers.clone());
            }
        }

        let vault_secret_key = if !secret_payload.is_empty() {
            let serialized = Value::Object(secret_payload).to_string();
            push_dispatcharr_secret(
                &mut out,
                app,
                vault_key.clone(),
                format!("Live TV Source: {name}"),
                if is_xc {
                    "xtream_credentials"
                } else {
                    "m3u_url"
                },
                &serialized,
            );
            Some(vault_key)
        } else {
            None
        };

        let host_hint = server_url.as_deref().and_then(safe_host_hint);
        let enabled = item
            .get("is_active")
            .or_else(|| item.get("enabled"))
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let max_connections = item
            .get("max_streams")
            .or_else(|| item.get("max_connections"))
            .and_then(Value::as_i64)
            .unwrap_or(1)
            .max(1);
        let user_agent = item
            .get("user_agent")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let priority = item
            .get("priority")
            .and_then(Value::as_i64)
            .and_then(|v| i32::try_from(v).ok())
            .unwrap_or(idx as i32);

        out.ecosystem.livetv_sources.push(HarvestedLiveTvSource {
            id: source_id,
            source_app_id: app.id.clone(),
            name,
            kind,
            enabled,
            priority,
            host_hint,
            vault_secret_key,
            user_agent,
            max_connections,
            allow_private_ip: false,
        });
    }

    // 2. Channel groups (`/api/channels/groups/`)
    let groups_val = get_json("/api/channels/groups/").await?;
    let mut group_id_map: std::collections::BTreeMap<String, String> =
        std::collections::BTreeMap::new();
    for (idx, item) in unwrap_drf_list(&groups_val).into_iter().enumerate() {
        let raw_id = item
            .get("id")
            .and_then(value_id_string)
            .unwrap_or_else(|| format!("{}", idx + 1));
        let group_id = format!("dispatcharr-grp-{}", sanitize_fragment(&raw_id));
        group_id_map.insert(raw_id, group_id.clone());
        let name = item
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Imported Group")
            .to_string();
        let lower = name.to_ascii_lowercase();
        let is_adult = item
            .get("is_adult")
            .and_then(Value::as_bool)
            .unwrap_or_else(|| {
                lower.contains("adult") || lower.contains("xxx") || lower.contains("18+")
            });
        let hidden = item.get("hidden").and_then(Value::as_bool).unwrap_or(false);
        let sort_order = item
            .get("sort_order")
            .or_else(|| item.get("position"))
            .and_then(Value::as_i64)
            .and_then(|v| i32::try_from(v).ok())
            .unwrap_or(idx as i32);

        out.ecosystem.livetv_groups.push(HarvestedLiveTvGroup {
            id: group_id,
            source_app_id: app.id.clone(),
            name,
            sort_order,
            hidden,
            is_adult,
        });
    }

    // 3. Channels (`/api/channels/channels/`)
    let channels_val = get_json("/api/channels/channels/").await?;
    for (idx, item) in unwrap_drf_list(&channels_val).into_iter().enumerate() {
        let raw_id = item
            .get("id")
            .and_then(value_id_string)
            .unwrap_or_else(|| format!("{}", idx + 1));
        let channel_id = format!("dispatcharr-ch-{}", sanitize_fragment(&raw_id));
        let name = item
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Imported Channel")
            .to_string();
        let channel_number = item.get("channel_number").and_then(|v| {
            v.as_f64()
                .or_else(|| v.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
        });
        let raw_group_id = item
            .get("channel_group_id")
            .or_else(|| item.get("channel_group"))
            .or_else(|| item.get("group_id"))
            .and_then(value_id_string);
        let group_id = raw_group_id.and_then(|gid| group_id_map.get(&gid).cloned());
        let tvg_id = item
            .get("tvg_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let logo_url_hint = item
            .get("logo_url")
            .or_else(|| item.get("logo").and_then(|l| l.get("url")))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(redact_url_secrets);
        let enabled = item
            .get("enabled")
            .or_else(|| item.get("is_active"))
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let slug = format!(
            "{}-{}",
            sanitize_fragment(&name),
            sanitize_fragment(&raw_id)
        );

        out.ecosystem.livetv_channels.push(HarvestedLiveTvChannel {
            id: channel_id,
            source_app_id: app.id.clone(),
            channel_number,
            name,
            slug,
            group_id,
            tvg_id,
            logo_url_hint,
            enabled,
        });
    }

    // 4. EPG sources (`/api/epg/sources/`)
    let epg_val = get_json("/api/epg/sources/").await?;
    for (idx, item) in unwrap_drf_list(&epg_val).into_iter().enumerate() {
        let raw_id = item
            .get("id")
            .and_then(value_id_string)
            .unwrap_or_else(|| format!("{}", idx + 1));
        let epg_id = format!("dispatcharr-epg-{}", sanitize_fragment(&raw_id));
        let name = item
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Imported EPG Source")
            .to_string();
        let src_type = item
            .get("source_type")
            .or_else(|| item.get("kind"))
            .and_then(Value::as_str)
            .unwrap_or("xmltv")
            .to_ascii_lowercase();
        let kind = match src_type.as_str() {
            "schedules_direct" | "sd" => "schedules_direct",
            "xtream" | "xtream_epg" => "xtream_epg",
            "xmltv_file" | "file" => "xmltv_file",
            _ => "xmltv_url",
        }
        .to_string();
        let raw_url = item
            .get("url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let api_key = item
            .get("api_key")
            .or_else(|| item.get("password"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);

        let vault_key = format!("livetv.epg.{epg_id}");
        let mut secret_payload = serde_json::Map::new();
        if let Some(ref u) = raw_url {
            secret_payload.insert("url".into(), Value::String(u.clone()));
        }
        if let Some(ref k) = api_key {
            secret_payload.insert("api_key".into(), Value::String(k.clone()));
        }
        if let Some(user) = item
            .get("username")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            secret_payload.insert("username".into(), Value::String(user.to_string()));
        }

        let vault_secret_key = if !secret_payload.is_empty() {
            push_dispatcharr_secret(
                &mut out,
                app,
                vault_key.clone(),
                format!("Live TV EPG Source: {name}"),
                "epg_credentials",
                &Value::Object(secret_payload).to_string(),
            );
            Some(vault_key)
        } else {
            None
        };

        let url_hint = raw_url.as_deref().map(redact_url_secrets);
        let priority = item
            .get("priority")
            .and_then(Value::as_i64)
            .and_then(|v| i32::try_from(v).ok())
            .unwrap_or(idx as i32);
        let enabled = item
            .get("is_active")
            .or_else(|| item.get("enabled"))
            .and_then(Value::as_bool)
            .unwrap_or(true);

        out.ecosystem
            .livetv_epg_sources
            .push(HarvestedLiveTvEpgSource {
                id: epg_id,
                source_app_id: app.id.clone(),
                name,
                kind,
                url_hint,
                vault_secret_key,
                priority,
                enabled,
            });
    }

    app.reachable = true;
    app.url = Some(base.to_string());
    app.auth_status = if out.secrets.is_empty() {
        AuthHarvestStatus::NoAuthRequired
    } else {
        AuthHarvestStatus::HarvestedFromConfig
    };
    app.metadata.insert(
        "dispatcharr_counts".into(),
        json!({
            "sources": out.ecosystem.livetv_sources.len(),
            "groups": out.ecosystem.livetv_groups.len(),
            "channels": out.ecosystem.livetv_channels.len(),
            "epg_sources": out.ecosystem.livetv_epg_sources.len(),
        }),
    );

    Ok(out)
}

/// Compute a read-only dry-run diff comparing harvested Dispatcharr entities against current DB state.
pub async fn diff_dispatcharr_import(
    db: &Database,
    harvest: &HarvestOutput,
) -> Result<DispatcharrImportDiff> {
    let existing_sources: BTreeSet<String> = db
        .list_livetv_sources()
        .await?
        .into_iter()
        .map(|r| r.id)
        .collect();
    let existing_groups: BTreeSet<String> = db
        .list_livetv_channel_groups(true, true)
        .await?
        .into_iter()
        .map(|r| r.id)
        .collect();
    let existing_channels: BTreeSet<String> = db
        .list_livetv_channels_all()
        .await?
        .into_iter()
        .map(|r| r.id)
        .collect();
    let existing_epg: BTreeSet<String> = db
        .list_livetv_epg_sources()
        .await?
        .into_iter()
        .map(|r| r.id)
        .collect();

    let mut diff = DispatcharrImportDiff {
        secrets_to_seal: harvest.secrets.len(),
        ..Default::default()
    };
    for s in &harvest.ecosystem.livetv_sources {
        if existing_sources.contains(&s.id) {
            diff.sources_to_update += 1;
        } else {
            diff.sources_to_add += 1;
        }
    }
    for g in &harvest.ecosystem.livetv_groups {
        if existing_groups.contains(&g.id) {
            diff.groups_to_update += 1;
        } else {
            diff.groups_to_add += 1;
        }
    }
    for c in &harvest.ecosystem.livetv_channels {
        if existing_channels.contains(&c.id) {
            diff.channels_to_update += 1;
        } else {
            diff.channels_to_add += 1;
        }
    }
    for e in &harvest.ecosystem.livetv_epg_sources {
        if existing_epg.contains(&e.id) {
            diff.epg_sources_to_update += 1;
        } else {
            diff.epg_sources_to_add += 1;
        }
    }

    Ok(diff)
}

/// Apply (or dry-run) a harvested Dispatcharr migration into `monarr.db`, sealing ALL secrets into
/// `secrets_vault` via `SecretVault`, capturing a pre-apply rollback snapshot in `transition_snapshots`,
/// and recording the secret-free session JSON in `transition_sessions`.
pub async fn apply_dispatcharr_import(
    db: &Database,
    vault: &SecretVault,
    session_id: &str,
    app: &DiscoveredApp,
    harvest: &HarvestOutput,
    dry_run: bool,
) -> Result<DispatcharrImportOutcome> {
    let diff = diff_dispatcharr_import(db, harvest).await?;
    if dry_run {
        return Ok(DispatcharrImportOutcome {
            dry_run: true,
            applied: false,
            session_id: session_id.to_string(),
            snapshot_id: None,
            diff,
            sealed_vault_keys: Vec::new(),
        });
    }

    let now = Utc::now();
    let now_rfc3339 = now.to_rfc3339();

    // 1. Capture pre-apply rollback snapshot (strictly secret-free rows)
    let pre_sources = db.list_livetv_sources().await?;
    let pre_groups = db.list_livetv_channel_groups(true, true).await?;
    let pre_channels = db.list_livetv_channels_all().await?;
    let pre_epg_sources = db.list_livetv_epg_sources().await?;
    let pre_vault_keys: BTreeSet<String> = db
        .list_vault_secrets_meta()
        .await?
        .into_iter()
        .map(|m| m.key)
        .collect();

    let pre_source_ids: BTreeSet<String> = pre_sources.iter().map(|r| r.id.clone()).collect();
    let pre_group_ids: BTreeSet<String> = pre_groups.iter().map(|r| r.id.clone()).collect();
    let pre_channel_ids: BTreeSet<String> = pre_channels.iter().map(|r| r.id.clone()).collect();
    let pre_epg_ids: BTreeSet<String> = pre_epg_sources.iter().map(|r| r.id.clone()).collect();

    let added_source_ids: Vec<String> = harvest
        .ecosystem
        .livetv_sources
        .iter()
        .filter(|s| !pre_source_ids.contains(&s.id))
        .map(|s| s.id.clone())
        .collect();
    let added_group_ids: Vec<String> = harvest
        .ecosystem
        .livetv_groups
        .iter()
        .filter(|g| !pre_group_ids.contains(&g.id))
        .map(|g| g.id.clone())
        .collect();
    let added_channel_ids: Vec<String> = harvest
        .ecosystem
        .livetv_channels
        .iter()
        .filter(|c| !pre_channel_ids.contains(&c.id))
        .map(|c| c.id.clone())
        .collect();
    let added_epg_source_ids: Vec<String> = harvest
        .ecosystem
        .livetv_epg_sources
        .iter()
        .filter(|e| !pre_epg_ids.contains(&e.id))
        .map(|e| e.id.clone())
        .collect();
    let added_vault_keys: Vec<String> = harvest
        .secrets
        .iter()
        .filter(|s| !pre_vault_keys.contains(&s.vault_key))
        .map(|s| s.vault_key.clone())
        .collect();

    // 2. Persist secret-free TransitionSessionRow BEFORE inserting snapshot (FK on session_id)
    let discovery_report = DiscoveryReport {
        discovered_at: now,
        docker_available: false,
        docker_error: None,
        apps: vec![app.clone()],
        ecosystem: harvest.ecosystem.clone(),
        secrets_sealed_count: harvest.secrets.len(),
        unresolved_secrets: Vec::new(),
        warnings: harvest.warnings.clone(),
    };
    let topology = analyze_topology(&discovery_report);
    let plan = build_transition_plan(&discovery_report, &topology);

    let session_row = TransitionSessionRow {
        id: session_id.to_string(),
        phase: TransitionPhase::ShadowSynced.as_str().to_string(),
        discovery_json: serde_json::to_value(&discovery_report)
            .map_err(|e| MonarrError::Parse(e.to_string()))?,
        topology_json: serde_json::to_value(&topology)
            .map_err(|e| MonarrError::Parse(e.to_string()))?,
        plan_json: serde_json::to_value(&plan).map_err(|e| MonarrError::Parse(e.to_string()))?,
        parity_json: Value::Null,
        cutover_domains: vec!["live_tv".to_string()],
        last_error: None,
        created_at: now,
        updated_at: now,
    };
    db.upsert_transition_session(&session_row).await?;

    let snapshot_id = format!("snap-dispatcharr-{}", Uuid::new_v4());
    let snap_payload = DispatcharrRollbackSnapshot {
        kind: "dispatcharr_livetv_import_v1".to_string(),
        pre_sources,
        pre_groups,
        pre_channels,
        pre_epg_sources,
        added_source_ids,
        added_group_ids,
        added_channel_ids,
        added_epg_source_ids,
        added_vault_keys,
    };
    db.insert_transition_snapshot(&TransitionSnapshotRow {
        id: snapshot_id.clone(),
        session_id: session_id.to_string(),
        label: "pre-dispatcharr-import".to_string(),
        config_overlay_json: serde_json::to_value(&snap_payload)
            .map_err(|e| MonarrError::Parse(e.to_string()))?,
        modules_json: json!(["live_tv"]),
        db_backup_path: None,
        created_at: now,
    })
    .await?;

    // 3. Seal every harvested secret into AES-256-GCM SecretVault (ZERO plaintext in SQLite!)
    let mut sealed_vault_keys = Vec::with_capacity(harvest.secrets.len());
    for secret in &harvest.secrets {
        let (ct, nonce) = vault.seal(&secret.vault_key, secret.value.expose_secret())?;
        let hint = format!("sealed:{}", secret.field);
        db.upsert_vault_secret(&secret.vault_key, &ct, &nonce, &secret.label, &hint)
            .await?;
        sealed_vault_keys.push(secret.vault_key.clone());
    }

    // 4. Upsert normalized Live TV rows (respecting FK order: sources -> groups -> channels -> epg)
    for src in &harvest.ecosystem.livetv_sources {
        db.upsert_livetv_source(&LiveTvSourceRow {
            id: src.id.clone(),
            name: src.name.clone(),
            kind: src.kind.clone(),
            enabled: src.enabled,
            priority: src.priority,
            host_hint: src.host_hint.clone(),
            vault_secret_key: src.vault_secret_key.clone(),
            user_agent: src.user_agent.clone(),
            max_connections: src.max_connections,
            allow_private_ip: src.allow_private_ip,
            refresh_interval_secs: 43_200,
            filter_groups_json: "[]".to_string(),
            max_streams_cap: 25_000,
            account_status: None,
            account_expires_at: None,
            upstream_max_conns: None,
            last_sync_at: None,
            last_sync_streams: 0,
            last_error: None,
            created_at: now_rfc3339.clone(),
            updated_at: now_rfc3339.clone(),
        })
        .await?;
    }

    for grp in &harvest.ecosystem.livetv_groups {
        db.upsert_livetv_channel_group(&LiveTvChannelGroupRow {
            id: grp.id.clone(),
            xc_category_id: None,
            name: grp.name.clone(),
            sort_order: grp.sort_order,
            hidden: grp.hidden,
            is_adult: grp.is_adult,
            created_at: now_rfc3339.clone(),
            updated_at: now_rfc3339.clone(),
        })
        .await?;
    }

    for ch in &harvest.ecosystem.livetv_channels {
        db.upsert_livetv_channel(&LiveTvChannelRow {
            id: ch.id.clone(),
            xc_stream_id: None,
            channel_number: ch.channel_number,
            name: ch.name.clone(),
            slug: ch.slug.clone(),
            group_id: ch.group_id.clone(),
            logo_url_hint: ch.logo_url_hint.clone(),
            logo_cache_key: None,
            epg_channel_id: None,
            epg_match_mode: "auto".to_string(),
            dummy_epg_block_mins: 240,
            timeshift_mins: 0,
            stream_profile_id: None,
            is_hd: true,
            is_favorite: false,
            catchup_mode: None,
            catchup_days: 0,
            catchup_source_template: None,
            enabled: ch.enabled,
            created_at: now_rfc3339.clone(),
            updated_at: now_rfc3339.clone(),
        })
        .await?;
    }

    for epg in &harvest.ecosystem.livetv_epg_sources {
        db.upsert_livetv_epg_source(&LiveTvEpgSourceRow {
            id: epg.id.clone(),
            name: epg.name.clone(),
            kind: epg.kind.clone(),
            source_id: None,
            vault_secret_key: epg.vault_secret_key.clone(),
            url_hint: epg.url_hint.clone(),
            priority: epg.priority,
            refresh_interval_secs: 21_600,
            retention_past_hours: 4,
            retention_future_hours: 168,
            ingest_matched_only: true,
            allow_private_ip: false,
            enabled: epg.enabled,
            etag: None,
            last_modified: None,
            last_sync_at: None,
            last_channel_count: 0,
            last_programme_count: 0,
            last_error: None,
            created_at: now_rfc3339.clone(),
            updated_at: now_rfc3339.clone(),
        })
        .await?;
    }

    Ok(DispatcharrImportOutcome {
        dry_run: false,
        applied: true,
        session_id: session_id.to_string(),
        snapshot_id: Some(snapshot_id),
        diff,
        sealed_vault_keys,
    })
}

/// Roll back a previously applied Dispatcharr import using its persisted `transition_snapshots`
/// record, restoring exact pre-import Live TV rows and deleting newly inserted rows/vault keys.
pub async fn rollback_dispatcharr_import(
    db: &Database,
    snapshot_id: &str,
) -> Result<DispatcharrRollbackOutcome> {
    let snap_row = db
        .get_transition_snapshot(snapshot_id)
        .await?
        .ok_or_else(|| {
            MonarrError::NotFound(format!("transition snapshot '{snapshot_id}' not found"))
        })?;

    let snap: DispatcharrRollbackSnapshot = serde_json::from_value(snap_row.config_overlay_json)
        .map_err(|e| {
            MonarrError::Parse(format!(
                "invalid Dispatcharr rollback snapshot payload: {e}"
            ))
        })?;
    if snap.kind != "dispatcharr_livetv_import_v1" {
        return Err(MonarrError::Parse(format!(
            "snapshot '{snapshot_id}' is not a Dispatcharr Live TV snapshot"
        )));
    }

    // Delete newly added rows in reverse FK order (channels -> groups -> epg -> sources)
    for id in &snap.added_channel_ids {
        let _ = db.delete_livetv_channel(id).await?;
    }
    for id in &snap.added_group_ids {
        let _ = db.delete_livetv_channel_group(id).await?;
    }
    for id in &snap.added_epg_source_ids {
        let _ = db.delete_livetv_epg_source(id).await?;
    }
    for id in &snap.added_source_ids {
        let _ = db.delete_livetv_source(id).await?;
    }

    let mut removed_vault_keys = 0usize;
    for key in &snap.added_vault_keys {
        if db.delete_vault_secret(key).await? {
            removed_vault_keys += 1;
        }
    }

    // Restore pre-import rows in FK order
    for src in &snap.pre_sources {
        db.upsert_livetv_source(src).await?;
    }
    for grp in &snap.pre_groups {
        db.upsert_livetv_channel_group(grp).await?;
    }
    for ch in &snap.pre_channels {
        db.upsert_livetv_channel(ch).await?;
    }
    for epg in &snap.pre_epg_sources {
        db.upsert_livetv_epg_source(epg).await?;
    }

    Ok(DispatcharrRollbackOutcome {
        snapshot_id: snapshot_id.to_string(),
        restored_sources: snap.pre_sources.len(),
        restored_groups: snap.pre_groups.len(),
        restored_channels: snap.pre_channels.len(),
        restored_epg_sources: snap.pre_epg_sources.len(),
        removed_vault_keys,
    })
}

/// Helper to construct a baseline `DiscoveredApp` for a manual Dispatcharr `:9191` target.
pub fn new_dispatcharr_discovered_app(id: &str, base_url: &str) -> DiscoveredApp {
    let normalized_url = base_url.trim_end_matches('/').to_string();
    DiscoveredApp {
        id: id.to_string(),
        kind: UpstreamAppKind::Dispatcharr,
        name: "Dispatcharr".to_string(),
        family: UpstreamAppKind::Dispatcharr.family(),
        sources: vec![crate::types::DiscoverySource::ManualRemote],
        url: Some(normalized_url.clone()),
        candidate_urls: if normalized_url.is_empty() {
            Vec::new()
        } else {
            vec![normalized_url]
        },
        url_base: None,
        port: Url::parse(base_url).ok().and_then(|u| u.port()),
        reachable: false,
        container_id: None,
        container_name: None,
        container_image: None,
        container_running: None,
        compose_file: None,
        compose_service: None,
        unraid_template: None,
        config_dir: None,
        config_file: None,
        db_file: None,
        mounts: Vec::new(),
        root_folders: Vec::new(),
        download_dirs: Vec::new(),
        username: None,
        vault_slots: Vec::new(),
        auth_status: AuthHarvestStatus::NeedsManualSecret {
            missing_fields: vec!["password".to_string()],
        },
        recommended_modules: UpstreamAppKind::Dispatcharr.recommended_modules().to_vec(),
        notes: Vec::new(),
        metadata: std::collections::BTreeMap::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn dispatcharr_mock_harvest_zero_plaintext_secrets_dry_run_apply_and_rollback() {
        const LOGIN_PASS: &str = "DispAdminSuperPass_9191";
        const JWT_ACCESS: &str = "eyJ_mock_dispatcharr_access_secret_token";
        const JWT_REFRESH: &str = "eyJ_mock_dispatcharr_refresh_secret_token";
        const M3U_SECRET: &str = "m3u_secret_token_xyz987";
        const XC_PASS: &str = "xc_provider_ultra_secret_pw";
        const EPG_API_KEY: &str = "epg_secret_key_abc456";

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");
                    let mut parts = first_line.split_whitespace();
                    let method = parts.next().unwrap_or("");
                    let path = parts.next().unwrap_or("");
                    let has_bearer = req.contains(&format!("Authorization: Bearer {JWT_ACCESS}"))
                        || req.contains(&format!("authorization: Bearer {JWT_ACCESS}"));

                    let (status, body) = match (method, path) {
                        ("POST", "/api/accounts/token/") => (
                            "200 OK",
                            json!({
                                "access": JWT_ACCESS,
                                "refresh": JWT_REFRESH
                            })
                            .to_string(),
                        ),
                        ("GET", "/api/m3u/accounts/") if has_bearer => (
                            "200 OK",
                            json!({
                                "results": [
                                    {
                                        "id": 1,
                                        "name": "Provider M3U",
                                        "account_type": "M3U",
                                        "server_url": format!("https://iptv.example.com/get.php?token={M3U_SECRET}"),
                                        "max_streams": 4,
                                        "is_active": true,
                                        "user_agent": "TiviMate/4.7"
                                    },
                                    {
                                        "id": 2,
                                        "name": "Provider XC",
                                        "account_type": "XC",
                                        "server_url": "https://xc.example.com:8080",
                                        "username": "xc_user_42",
                                        "password": XC_PASS,
                                        "max_streams": 2,
                                        "is_active": true
                                    }
                                ]
                            })
                            .to_string(),
                        ),
                        ("GET", "/api/channels/groups/") if has_bearer => (
                            "200 OK",
                            json!([
                                { "id": 10, "name": "Sports", "sort_order": 1, "is_adult": false },
                                { "id": 11, "name": "News", "sort_order": 2, "is_adult": false }
                            ])
                            .to_string(),
                        ),
                        ("GET", "/api/channels/channels/") if has_bearer => (
                            "200 OK",
                            json!({
                                "results": [
                                    {
                                        "id": 101,
                                        "channel_number": 101.0,
                                        "name": "ESPN HD",
                                        "channel_group_id": 10,
                                        "tvg_id": "ESPN.us",
                                        "logo_url": format!("https://logos.example.com/espn.png?apikey={EPG_API_KEY}"),
                                        "enabled": true
                                    },
                                    {
                                        "id": 102,
                                        "channel_number": 102.5,
                                        "name": "BBC World",
                                        "channel_group_id": 11,
                                        "tvg_id": "BBCWorld.uk",
                                        "enabled": true
                                    }
                                ]
                            })
                            .to_string(),
                        ),
                        ("GET", "/api/epg/sources/") if has_bearer => (
                            "200 OK",
                            json!([
                                {
                                    "id": 20,
                                    "name": "Primary XMLTV",
                                    "source_type": "xmltv",
                                    "url": format!("https://epg.example.com/guide.xml.gz?apikey={EPG_API_KEY}"),
                                    "is_active": true
                                }
                            ])
                            .to_string(),
                        ),
                        _ => ("401 Unauthorized", r#"{"detail":"unauthorized"}"#.to_string()),
                    };

                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        });

        let base_url = format!("http://{addr}");
        let mut app = new_dispatcharr_discovered_app("dispatcharr-main", &base_url);
        let creds = DispatcharrCredentials::username_password("admin", LOGIN_PASS);

        // 1. Harvest from mock Dispatcharr :9191
        let harvest = harvest_dispatcharr_api(&base_url, Some(&creds), &mut app)
            .await
            .expect("harvest dispatcharr api");

        assert_eq!(harvest.ecosystem.livetv_sources.len(), 2);
        assert_eq!(harvest.ecosystem.livetv_groups.len(), 2);
        assert_eq!(harvest.ecosystem.livetv_channels.len(), 2);
        assert_eq!(harvest.ecosystem.livetv_epg_sources.len(), 1);
        assert!(
            harvest.secrets.len() >= 5,
            "expected login password, refresh token, 2 source secrets, and 1 EPG secret"
        );
        assert!(harvest
            .secrets
            .iter()
            .any(|s| s.vault_key == "livetv.source.dispatcharr-src-1"
                && s.value.expose_secret().contains(M3U_SECRET)));
        assert!(harvest
            .secrets
            .iter()
            .any(|s| s.vault_key == "livetv.source.dispatcharr-src-2"
                && s.value.expose_secret().contains(XC_PASS)));
        assert!(harvest
            .secrets
            .iter()
            .any(|s| s.vault_key == "livetv.epg.dispatcharr-epg-20"
                && s.value.expose_secret().contains(EPG_API_KEY)));

        // 2. Open fresh SQLite DB + SecretVault, seed 1 pre-existing source so rollback proves
        //    pre-import state preservation AND newly added row removal.
        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("monarr.db");
        let db = Database::open(&db_path).unwrap();
        let vault = SecretVault::from_raw_key([0x42u8; 32]);
        let now_s = Utc::now().to_rfc3339();
        db.upsert_livetv_source(&LiveTvSourceRow {
            id: "pre-existing-src".into(),
            name: "Pre-existing Source".into(),
            kind: "m3u".into(),
            enabled: true,
            priority: 0,
            host_hint: Some("https://existing.example".into()),
            vault_secret_key: None,
            user_agent: None,
            max_connections: 1,
            allow_private_ip: false,
            refresh_interval_secs: 43_200,
            filter_groups_json: "[]".into(),
            max_streams_cap: 25_000,
            account_status: None,
            account_expires_at: None,
            upstream_max_conns: None,
            last_sync_at: None,
            last_sync_streams: 0,
            last_error: None,
            created_at: now_s.clone(),
            updated_at: now_s,
        })
        .await
        .unwrap();

        // 3. Dry-run diff writes 0 rows and reports exact expected adds.
        let dry = apply_dispatcharr_import(&db, &vault, "sess-disp-1", &app, &harvest, true)
            .await
            .unwrap();
        assert!(dry.dry_run && !dry.applied);
        assert_eq!(dry.diff.sources_to_add, 2);
        assert_eq!(dry.diff.groups_to_add, 2);
        assert_eq!(dry.diff.channels_to_add, 2);
        assert_eq!(dry.diff.epg_sources_to_add, 1);
        assert_eq!(db.list_livetv_sources().await.unwrap().len(), 1);

        // 4. Real apply writes normalized rows, seals secrets into vault, saves rollback snapshot.
        let applied = apply_dispatcharr_import(&db, &vault, "sess-disp-1", &app, &harvest, false)
            .await
            .unwrap();
        assert!(!applied.dry_run && applied.applied);
        assert_eq!(applied.diff, dry.diff);
        let snap_id = applied.snapshot_id.expect("rollback snapshot id");
        assert_eq!(db.list_livetv_sources().await.unwrap().len(), 3);
        assert_eq!(
            db.list_livetv_channel_groups(true, true)
                .await
                .unwrap()
                .len(),
            2
        );
        assert_eq!(db.list_livetv_channels_all().await.unwrap().len(), 2);
        assert_eq!(db.list_livetv_epg_sources().await.unwrap().len(), 1);

        // Verify vault secrets can be decrypted back cleanly via SecretVault.
        let xc_blob = db
            .get_vault_secret_blob("livetv.source.dispatcharr-src-2")
            .await
            .unwrap()
            .expect("xc vault secret");
        let xc_open = vault
            .open(
                "livetv.source.dispatcharr-src-2",
                &xc_blob.ciphertext,
                &xc_blob.nonce,
            )
            .unwrap();
        assert!(xc_open.expose_secret().contains(XC_PASS));

        // 5. Prove ZERO plaintext secrets in transition_sessions JSON, transition_snapshots JSON,
        //    AND raw SQLite .db + .db-wal bytes!
        let sess = db
            .get_latest_transition_session()
            .await
            .unwrap()
            .expect("transition session");
        let snap = db
            .get_transition_snapshot(&snap_id)
            .await
            .unwrap()
            .expect("transition snapshot");
        let json_blob = format!(
            "{}\n{}\n{}\n{}",
            sess.discovery_json,
            sess.plan_json,
            snap.config_overlay_json,
            serde_json::to_string(&app).unwrap()
        );
        let mut raw_db_bytes = std::fs::read(&db_path).unwrap_or_default();
        if let Ok(wal) = std::fs::read(format!("{}-wal", db_path.display())) {
            raw_db_bytes.extend_from_slice(&wal);
        }
        let raw_db_str = String::from_utf8_lossy(&raw_db_bytes);

        for secret in [
            LOGIN_PASS,
            JWT_ACCESS,
            JWT_REFRESH,
            M3U_SECRET,
            XC_PASS,
            EPG_API_KEY,
        ] {
            assert!(
                !json_blob.contains(secret),
                "plaintext secret '{secret}' leaked into transition_sessions/snapshots JSON!"
            );
            assert!(
                !raw_db_str.contains(secret),
                "plaintext secret '{secret}' leaked into raw SQLite DB/WAL bytes!"
            );
        }

        // 6. Rollback restores exact pre-import Live TV state and removes imported vault keys!
        let rb = rollback_dispatcharr_import(&db, &snap_id).await.unwrap();
        assert_eq!(rb.restored_sources, 1);
        assert_eq!(rb.restored_groups, 0);
        assert_eq!(rb.restored_channels, 0);
        assert_eq!(rb.restored_epg_sources, 0);
        assert!(rb.removed_vault_keys >= 5);

        let sources_after = db.list_livetv_sources().await.unwrap();
        assert_eq!(sources_after.len(), 1);
        assert_eq!(sources_after[0].id, "pre-existing-src");
        assert!(db
            .list_livetv_channel_groups(true, true)
            .await
            .unwrap()
            .is_empty());
        assert!(db.list_livetv_channels_all().await.unwrap().is_empty());
        assert!(db.list_livetv_epg_sources().await.unwrap().is_empty());
        assert!(db
            .get_vault_secret_blob("livetv.source.dispatcharr-src-2")
            .await
            .unwrap()
            .is_none());

        server.abort();
    }
}
