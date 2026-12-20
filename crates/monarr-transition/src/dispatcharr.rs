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
use monarr_db::rusqlite::{params, OptionalExtension};
use monarr_db::{Database, TransitionSessionRow, TransitionSnapshotRow};
use monarr_kernel::{
    read_bounded_json, redact_error, validate_http_url_with_policy, HttpClientPool, IpScopePolicy,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::time::Duration;
use url::Url;
use uuid::Uuid;

const MAX_DISPATCHARR_TOKEN_BYTES: usize = 1024 * 1024;
const MAX_DISPATCHARR_API_JSON_BYTES: usize = 16 * 1024 * 1024;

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
struct SavedVaultRow {
    key: String,
    ciphertext: Vec<u8>,
    nonce: Vec<u8>,
    label: String,
    hint: String,
    updated_at: String,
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
    #[serde(default)]
    overwritten_vault_rows: Vec<SavedVaultRow>,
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

const MAX_DRF_PAGES: usize = 100;

fn scrub_dispatcharr_base_url(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    if let Ok(mut parsed) = Url::parse(trimmed) {
        let _ = parsed.set_username("");
        let _ = parsed.set_password(None);
        parsed.set_query(None);
        parsed.set_fragment(None);
        return parsed.as_str().trim_end_matches('/').to_string();
    }
    redact_url_secrets(trimmed)
}

fn dispatcharr_entity_id(app_id: &str, kind: &str, raw_id: &str) -> String {
    let id_frag = crate::harvesters::bounded_slot_fragment(raw_id, 24);
    if app_id == "dispatcharr" {
        format!("dispatcharr-{kind}-{id_frag}")
    } else {
        let app_frag = crate::harvesters::bounded_slot_fragment(app_id, 24);
        format!("disp-{app_frag}-{kind}-{id_frag}")
    }
}

fn dispatcharr_auth_vault_key(app_id: &str, field: &str) -> String {
    format!(
        "dispatcharr.{}.{field}",
        crate::harvesters::bounded_slot_fragment(app_id, 60)
    )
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
    let validated_base =
        validate_http_url_with_policy(base, IpScopePolicy::AllowPrivateButBlockMetadata)
            .map_err(|e| MonarrError::Policy(format!("invalid Dispatcharr URL: {e}")))?;
    let base = validated_base.as_str().trim_end_matches('/');

    let client = HttpClientPool::shared().no_redirect_lan_safe().clone();

    let mut out = HarvestOutput::default();
    let mut bearer: Option<SecretString> = None;

    if let Some(c) = creds {
        if let Some(ref tok) = c.bearer_token {
            bearer = Some(tok.clone());
            push_dispatcharr_secret(
                &mut out,
                app,
                dispatcharr_auth_vault_key(&app.id, "bearer_token"),
                format!("{} API Token", app.name),
                "bearer_token",
                tok.expose_secret(),
            );
        } else if let (Some(ref user), Some(ref pass)) = (&c.username, &c.password) {
            app.username = Some(user.clone());
            push_dispatcharr_secret(
                &mut out,
                app,
                dispatcharr_auth_vault_key(&app.id, "password"),
                format!("{} Password", app.name),
                "password",
                pass.expose_secret(),
            );
            let token_url = format!("{base}/api/accounts/token/");
            let validated_token_url = validate_http_url_with_policy(
                &token_url,
                IpScopePolicy::AllowPrivateButBlockMetadata,
            )?;
            let resp = client
                .post(validated_token_url)
                .timeout(Duration::from_secs(15))
                .json(&json!({
                    "username": user,
                    "password": pass.expose_secret(),
                }))
                .send()
                .await
                .map_err(|e| {
                    MonarrError::Network(format!(
                        "dispatcharr token request failed: {}",
                        redact_error(&e)
                    ))
                })?;
            if resp.status().is_redirection() {
                return Err(MonarrError::Policy(format!(
                    "dispatcharr token request refused HTTP redirect {} (redirect following disabled to protect credentials)",
                    resp.status().as_u16()
                )));
            }
            if !resp.status().is_success() {
                return Err(MonarrError::Policy(format!(
                    "dispatcharr authentication rejected (HTTP {})",
                    resp.status().as_u16()
                )));
            }
            let body: Value = read_bounded_json(resp, MAX_DISPATCHARR_TOKEN_BYTES).await?;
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
                    dispatcharr_auth_vault_key(&app.id, "refresh_token"),
                    format!("{} Refresh Token", app.name),
                    "refresh_token",
                    refresh,
                );
            }
        }
    }

    let get_drf_all = |initial_path: &str| {
        let initial_path_owned = initial_path.to_string();
        let validated_base_owned = validated_base.clone();
        let base_origin = validated_base_owned.origin();
        let mut next_url = Some(format!("{base}{initial_path_owned}"));
        let client = client.clone();
        let bearer = bearer.clone();
        async move {
            let mut items = Vec::new();
            let mut pages = 0usize;
            while let Some(url) = next_url.take() {
                if pages >= MAX_DRF_PAGES {
                    return Err(MonarrError::Parse(format!(
                        "dispatcharr pagination exceeded {MAX_DRF_PAGES} pages on '{initial_path_owned}'"
                    )));
                }
                pages += 1;
                let parsed = Url::parse(&url).map_err(|e| {
                    MonarrError::Policy(format!("invalid dispatcharr next URL: {e}"))
                })?;
                if parsed.origin() != base_origin {
                    return Err(MonarrError::Policy(
                        "dispatcharr pagination refused cross-origin next URL".into(),
                    ));
                }
                let validated_url = validate_http_url_with_policy(
                    parsed.as_str(),
                    IpScopePolicy::AllowPrivateButBlockMetadata,
                )?;
                let mut req = client
                    .get(validated_url)
                    .timeout(Duration::from_secs(15))
                    .header("Accept", "application/json");
                if let Some(ref b) = bearer {
                    req = req.header("Authorization", format!("Bearer {}", b.expose_secret()));
                }
                let resp = req.send().await.map_err(|e| {
                    MonarrError::Network(format!("dispatcharr GET failed: {}", redact_error(&e)))
                })?;
                if resp.status().is_redirection() {
                    return Err(MonarrError::Policy(format!(
                        "dispatcharr GET refused HTTP redirect {} (redirect following disabled)",
                        resp.status().as_u16()
                    )));
                }
                if !resp.status().is_success() {
                    return Err(MonarrError::Network(format!(
                        "dispatcharr GET returned HTTP {}",
                        resp.status().as_u16()
                    )));
                }
                let page_val =
                    read_bounded_json::<Value>(resp, MAX_DISPATCHARR_API_JSON_BYTES).await?;
                items.extend(unwrap_drf_list(&page_val));
                if let Some(raw_next) = page_val.get("next").and_then(Value::as_str) {
                    let trimmed = raw_next.trim();
                    if !trimmed.is_empty() {
                        let resolved = if trimmed.starts_with('/') {
                            validated_base_owned.join(trimmed).map_err(|e| {
                                MonarrError::Policy(format!("invalid DRF next path: {e}"))
                            })?
                        } else {
                            Url::parse(trimmed).map_err(|e| {
                                MonarrError::Policy(format!("invalid DRF next URL: {e}"))
                            })?
                        };
                        if resolved.origin() != base_origin {
                            return Err(MonarrError::Policy(
                                "dispatcharr pagination refused cross-origin next link".into(),
                            ));
                        }
                        next_url = Some(resolved.to_string());
                    }
                }
            }
            Ok::<_, MonarrError>(items)
        }
    };

    // 1. M3U / Xtream Codes accounts (`/api/m3u/accounts/`)
    for (idx, item) in get_drf_all("/api/m3u/accounts/")
        .await?
        .into_iter()
        .enumerate()
    {
        let raw_id = item
            .get("id")
            .and_then(value_id_string)
            .unwrap_or_else(|| format!("{}", idx + 1));
        let source_id = dispatcharr_entity_id(&app.id, "src", &raw_id);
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
    let mut group_id_map: std::collections::BTreeMap<String, String> =
        std::collections::BTreeMap::new();
    for (idx, item) in get_drf_all("/api/channels/groups/")
        .await?
        .into_iter()
        .enumerate()
    {
        let raw_id = item
            .get("id")
            .and_then(value_id_string)
            .unwrap_or_else(|| format!("{}", idx + 1));
        let group_id = dispatcharr_entity_id(&app.id, "grp", &raw_id);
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
    for (idx, item) in get_drf_all("/api/channels/channels/")
        .await?
        .into_iter()
        .enumerate()
    {
        let raw_id = item
            .get("id")
            .and_then(value_id_string)
            .unwrap_or_else(|| format!("{}", idx + 1));
        let channel_id = dispatcharr_entity_id(&app.id, "ch", &raw_id);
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
    for (idx, item) in get_drf_all("/api/epg/sources/")
        .await?
        .into_iter()
        .enumerate()
    {
        let raw_id = item
            .get("id")
            .and_then(value_id_string)
            .unwrap_or_else(|| format!("{}", idx + 1));
        let epg_id = dispatcharr_entity_id(&app.id, "epg", &raw_id);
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
    app.url = Some(scrub_dispatcharr_base_url(base));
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
    let pre_vault_rows: Vec<SavedVaultRow> = {
        let keys_to_overwrite: Vec<String> = harvest
            .secrets
            .iter()
            .map(|s| s.vault_key.clone())
            .collect();
        db.with_conn(move |conn| {
            let mut rows = Vec::new();
            for key in &keys_to_overwrite {
                if let Some(saved) = conn
                    .query_row(
                        "SELECT key, ciphertext, nonce, label, hint, updated_at FROM secrets_vault WHERE key = ?1",
                        params![key],
                        |r| {
                            Ok(SavedVaultRow {
                                key: r.get(0)?,
                                ciphertext: r.get(1)?,
                                nonce: r.get(2)?,
                                label: r.get(3)?,
                                hint: r.get(4)?,
                                updated_at: r.get(5)?,
                            })
                        },
                    )
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))?
                {
                    rows.push(saved);
                }
            }
            Ok(rows)
        })
        .await?
    };
    let overwritten_keys: BTreeSet<String> = pre_vault_rows.iter().map(|r| r.key.clone()).collect();
    let added_vault_keys: Vec<String> = harvest
        .secrets
        .iter()
        .filter(|s| {
            !pre_vault_keys.contains(&s.vault_key) && !overwritten_keys.contains(&s.vault_key)
        })
        .map(|s| s.vault_key.clone())
        .collect();

    // Refuse clobbering an existing multi-app session belonging to other domains/apps.
    if let Some(existing_session) = db.get_transition_session(session_id).await? {
        let foreign_domain = existing_session
            .cutover_domains
            .iter()
            .any(|d| d != "live_tv");
        let foreign_app = existing_session
            .discovery_json
            .get("apps")
            .and_then(Value::as_array)
            .is_some_and(|apps| {
                apps.iter()
                    .filter_map(|a| a.get("id").and_then(Value::as_str))
                    .any(|id| id != app.id)
            });
        if foreign_domain || foreign_app {
            return Err(MonarrError::Policy(format!(
                "transition session '{session_id}' already belongs to a multi-app or non-live_tv session; use a dedicated session_id"
            )));
        }
    }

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
        overwritten_vault_rows: pre_vault_rows,
    };
    let snap_row = TransitionSnapshotRow {
        id: snapshot_id.clone(),
        session_id: session_id.to_string(),
        label: "pre-dispatcharr-import".to_string(),
        config_overlay_json: serde_json::to_value(&snap_payload)
            .map_err(|e| MonarrError::Parse(e.to_string()))?,
        modules_json: json!(["live_tv"]),
        db_backup_path: None,
        created_at: now,
    };

    // 3. Seal every harvested secret into memory before opening the single atomic SQLite tx.
    type SealedVaultEntry = (String, Vec<u8>, Vec<u8>, String, String);
    let mut sealed_entries: Vec<SealedVaultEntry> = Vec::with_capacity(harvest.secrets.len());
    let mut sealed_vault_keys = Vec::with_capacity(harvest.secrets.len());
    for secret in &harvest.secrets {
        let (ct, nonce) = vault.seal(&secret.vault_key, secret.value.expose_secret())?;
        let hint = format!("sealed:{}", secret.field);
        sealed_vault_keys.push(secret.vault_key.clone());
        sealed_entries.push((
            secret.vault_key.clone(),
            ct,
            nonce.to_vec(),
            secret.label.clone(),
            hint,
        ));
    }

    // 4. Commit snapshot, Vault secrets, and all Live TV rows atomically in ONE transaction.
    let eco = harvest.ecosystem.clone();
    let now_str = now_rfc3339.clone();
    db.with_conn(move |conn| {
        let tx = conn
            .unchecked_transaction()
            .map_err(|e| MonarrError::Database(e.to_string()))?;

        tx.execute(
            "INSERT INTO transition_snapshots (
                id, session_id, label, config_overlay_json, modules_json, db_backup_path, created_at
             ) VALUES (?1,?2,?3,?4,?5,?6,?7)",
            params![
                snap_row.id,
                snap_row.session_id,
                snap_row.label,
                snap_row.config_overlay_json.to_string(),
                snap_row.modules_json.to_string(),
                snap_row.db_backup_path,
                snap_row.created_at.to_rfc3339(),
            ],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;

        for (key, ct, nonce, label, hint) in &sealed_entries {
            tx.execute(
                "INSERT INTO secrets_vault (key, ciphertext, nonce, label, hint, updated_at)
                 VALUES (?1,?2,?3,?4,?5,?6)
                 ON CONFLICT(key) DO UPDATE SET
                    ciphertext = excluded.ciphertext,
                    nonce = excluded.nonce,
                    label = excluded.label,
                    hint = excluded.hint,
                    updated_at = excluded.updated_at",
                params![key, ct, nonce, label, hint, now_str],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        }

        for src in &eco.livetv_sources {
            tx.execute(
                "INSERT INTO livetv_sources (
                    id, name, kind, enabled, priority, host_hint, vault_secret_key, user_agent,
                    max_connections, allow_private_ip, refresh_interval_secs, filter_groups_json,
                    max_streams_cap, account_status, account_expires_at, upstream_max_conns,
                    last_sync_at, last_sync_streams, last_error, sync_vod, sync_series,
                    filter_vod_categories_json, filter_series_categories_json, dvr_preempt_live,
                    default_stream_format, created_at, updated_at
                 ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24,?25,?26,?27)
                 ON CONFLICT(id) DO UPDATE SET
                    name = excluded.name,
                    kind = excluded.kind,
                    enabled = excluded.enabled,
                    priority = excluded.priority,
                    host_hint = excluded.host_hint,
                    vault_secret_key = excluded.vault_secret_key,
                    user_agent = excluded.user_agent,
                    max_connections = excluded.max_connections,
                    allow_private_ip = excluded.allow_private_ip,
                    refresh_interval_secs = excluded.refresh_interval_secs,
                    filter_groups_json = excluded.filter_groups_json,
                    max_streams_cap = excluded.max_streams_cap,
                    account_status = excluded.account_status,
                    account_expires_at = excluded.account_expires_at,
                    upstream_max_conns = excluded.upstream_max_conns,
                    last_sync_at = excluded.last_sync_at,
                    last_sync_streams = excluded.last_sync_streams,
                    last_error = excluded.last_error,
                    sync_vod = excluded.sync_vod,
                    sync_series = excluded.sync_series,
                    filter_vod_categories_json = excluded.filter_vod_categories_json,
                    filter_series_categories_json = excluded.filter_series_categories_json,
                    dvr_preempt_live = excluded.dvr_preempt_live,
                    default_stream_format = excluded.default_stream_format,
                    updated_at = excluded.updated_at",
                params![
                    src.id,
                    src.name,
                    src.kind,
                    i64::from(src.enabled),
                    src.priority,
                    src.host_hint,
                    src.vault_secret_key,
                    src.user_agent,
                    src.max_connections.max(1),
                    i64::from(src.allow_private_ip),
                    43_200i64,
                    "[]",
                    25_000i64,
                    Option::<String>::None,
                    Option::<String>::None,
                    Option::<i64>::None,
                    Option::<String>::None,
                    0i64,
                    Option::<String>::None,
                    1i64,
                    1i64,
                    "[]",
                    "[]",
                    1i64,
                    "ts",
                    now_str,
                    now_str,
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        }

        for grp in &eco.livetv_groups {
            let existing_xc: Option<i64> = tx
                .query_row(
                    "SELECT xc_category_id FROM livetv_channel_groups WHERE id = ?1",
                    params![grp.id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let xc_id = match existing_xc {
                Some(v) => v,
                None => {
                    let max_id: i64 = tx
                        .query_row(
                            "SELECT COALESCE(MAX(xc_category_id), 0) FROM livetv_channel_groups",
                            [],
                            |r| r.get(0),
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    max_id + 1
                }
            };
            tx.execute(
                "INSERT INTO livetv_channel_groups (
                    id, xc_category_id, name, sort_order, hidden, is_adult, created_at, updated_at
                 ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8)
                 ON CONFLICT(id) DO UPDATE SET
                    xc_category_id = COALESCE(livetv_channel_groups.xc_category_id, excluded.xc_category_id),
                    name = excluded.name,
                    sort_order = excluded.sort_order,
                    hidden = excluded.hidden,
                    is_adult = excluded.is_adult,
                    updated_at = excluded.updated_at",
                params![
                    grp.id,
                    xc_id,
                    grp.name,
                    grp.sort_order,
                    i64::from(grp.hidden),
                    i64::from(grp.is_adult),
                    now_str,
                    now_str,
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        }

        for ch in &eco.livetv_channels {
            let existing_xc: Option<i64> = tx
                .query_row(
                    "SELECT xc_stream_id FROM livetv_channels WHERE id = ?1",
                    params![ch.id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let xc_id = match existing_xc {
                Some(v) => v,
                None => {
                    let max_id: i64 = tx
                        .query_row(
                            "SELECT COALESCE(MAX(xc_stream_id), 0) FROM livetv_channels",
                            [],
                            |r| r.get(0),
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    max_id + 1
                }
            };
            let resolved_epg_channel_id: Option<String> = match ch.tvg_id.as_deref() {
                Some(tvg) if !tvg.trim().is_empty() => tx
                    .query_row(
                        "SELECT id FROM livetv_epg_channels
                         WHERE id = ?1 OR xmltv_id = ?1
                         ORDER BY CASE WHEN id = ?1 THEN 0 ELSE 1 END, id ASC
                         LIMIT 1",
                        params![tvg.trim()],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))?,
                _ => None,
            };
            tx.execute(
                "INSERT INTO livetv_channels (
                    id, xc_stream_id, channel_number, name, slug, group_id, logo_url_hint,
                    logo_cache_key, epg_channel_id, epg_match_mode, dummy_epg_block_mins,
                    timeshift_mins, stream_profile_id, is_hd, is_favorite, catchup_mode,
                    catchup_days, catchup_source_template, enabled, created_at, updated_at
                 ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21)
                 ON CONFLICT(id) DO UPDATE SET
                    xc_stream_id = COALESCE(livetv_channels.xc_stream_id, excluded.xc_stream_id),
                    channel_number = excluded.channel_number,
                    name = excluded.name,
                    slug = excluded.slug,
                    group_id = excluded.group_id,
                    logo_url_hint = excluded.logo_url_hint,
                    logo_cache_key = excluded.logo_cache_key,
                    epg_channel_id = excluded.epg_channel_id,
                    epg_match_mode = excluded.epg_match_mode,
                    dummy_epg_block_mins = excluded.dummy_epg_block_mins,
                    timeshift_mins = excluded.timeshift_mins,
                    stream_profile_id = excluded.stream_profile_id,
                    is_hd = excluded.is_hd,
                    is_favorite = excluded.is_favorite,
                    catchup_mode = excluded.catchup_mode,
                    catchup_days = excluded.catchup_days,
                    catchup_source_template = excluded.catchup_source_template,
                    enabled = excluded.enabled,
                    updated_at = excluded.updated_at",
                params![
                    ch.id,
                    xc_id,
                    ch.channel_number,
                    ch.name,
                    ch.slug,
                    ch.group_id,
                    ch.logo_url_hint,
                    Option::<String>::None,
                    resolved_epg_channel_id,
                    "auto",
                    240i64,
                    0i64,
                    Option::<String>::None,
                    1i64,
                    0i64,
                    Option::<String>::None,
                    0i64,
                    Option::<String>::None,
                    i64::from(ch.enabled),
                    now_str,
                    now_str,
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        }

        for epg in &eco.livetv_epg_sources {
            tx.execute(
                "INSERT INTO livetv_epg_sources (
                    id, name, kind, source_id, vault_secret_key, url_hint, priority,
                    refresh_interval_secs, retention_past_hours, retention_future_hours,
                    ingest_matched_only, allow_private_ip, enabled, etag, last_modified,
                    last_sync_at, last_channel_count, last_programme_count, last_error,
                    created_at, updated_at
                 ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21)
                 ON CONFLICT(id) DO UPDATE SET
                    name = excluded.name,
                    kind = excluded.kind,
                    source_id = excluded.source_id,
                    vault_secret_key = excluded.vault_secret_key,
                    url_hint = excluded.url_hint,
                    priority = excluded.priority,
                    refresh_interval_secs = excluded.refresh_interval_secs,
                    retention_past_hours = excluded.retention_past_hours,
                    retention_future_hours = excluded.retention_future_hours,
                    ingest_matched_only = excluded.ingest_matched_only,
                    allow_private_ip = excluded.allow_private_ip,
                    enabled = excluded.enabled,
                    etag = excluded.etag,
                    last_modified = excluded.last_modified,
                    last_sync_at = excluded.last_sync_at,
                    last_channel_count = excluded.last_channel_count,
                    last_programme_count = excluded.last_programme_count,
                    last_error = excluded.last_error,
                    updated_at = excluded.updated_at",
                params![
                    epg.id,
                    epg.name,
                    epg.kind,
                    Option::<String>::None,
                    epg.vault_secret_key,
                    epg.url_hint,
                    epg.priority,
                    21_600i64,
                    4i64,
                    168i64,
                    1i64,
                    0i64,
                    i64::from(epg.enabled),
                    Option::<String>::None,
                    Option::<String>::None,
                    Option::<String>::None,
                    0i64,
                    0i64,
                    Option::<String>::None,
                    now_str,
                    now_str,
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        }

        tx.commit()
            .map_err(|e| MonarrError::Database(e.to_string()))
    })
    .await?;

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

    let restored_sources = snap.pre_sources.len();
    let restored_groups = snap.pre_groups.len();
    let restored_channels = snap.pre_channels.len();
    let restored_epg_sources = snap.pre_epg_sources.len();

    // Execute every delete and pre-import restore inside a single atomic SQLite transaction
    // so any constraint failure or crash mid-rollback leaves zero split state.
    let removed_vault_keys = db
        .with_conn(move |conn| {
            let tx = conn
                .unchecked_transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;

            // Delete newly added rows in reverse FK order (channels -> groups -> epg -> sources).
            for id in &snap.added_channel_ids {
                tx.execute("DELETE FROM livetv_channels WHERE id = ?1", params![id])
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
            }
            for id in &snap.added_group_ids {
                tx.execute(
                    "DELETE FROM livetv_channel_groups WHERE id = ?1",
                    params![id],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            }
            for id in &snap.added_epg_source_ids {
                tx.execute("DELETE FROM livetv_epg_sources WHERE id = ?1", params![id])
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
            }
            for id in &snap.added_source_ids {
                tx.execute("DELETE FROM livetv_sources WHERE id = ?1", params![id])
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
            }

            let mut removed_vault = 0usize;
            for key in &snap.added_vault_keys {
                let affected = tx
                    .execute("DELETE FROM secrets_vault WHERE key = ?1", params![key])
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                if affected > 0 {
                    removed_vault += 1;
                }
            }
            for saved in &snap.overwritten_vault_rows {
                tx.execute(
                    "INSERT INTO secrets_vault (key, ciphertext, nonce, label, hint, updated_at)
                     VALUES (?1,?2,?3,?4,?5,?6)
                     ON CONFLICT(key) DO UPDATE SET
                        ciphertext = excluded.ciphertext,
                        nonce = excluded.nonce,
                        label = excluded.label,
                        hint = excluded.hint,
                        updated_at = excluded.updated_at",
                    params![
                        saved.key,
                        saved.ciphertext,
                        saved.nonce,
                        saved.label,
                        saved.hint,
                        saved.updated_at,
                    ],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            }

            // Restore pre-import rows in FK order (sources -> groups -> channels -> epg sources).
            for row in &snap.pre_sources {
                tx.execute(
                    "INSERT INTO livetv_sources (
                        id, name, kind, enabled, priority, host_hint, vault_secret_key, user_agent,
                        max_connections, allow_private_ip, refresh_interval_secs, filter_groups_json,
                        max_streams_cap, account_status, account_expires_at, upstream_max_conns,
                        last_sync_at, last_sync_streams, last_error, sync_vod, sync_series,
                        filter_vod_categories_json, filter_series_categories_json, dvr_preempt_live,
                        default_stream_format, created_at, updated_at
                     ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24,?25,?26,?27)
                     ON CONFLICT(id) DO UPDATE SET
                        name = excluded.name,
                        kind = excluded.kind,
                        enabled = excluded.enabled,
                        priority = excluded.priority,
                        host_hint = excluded.host_hint,
                        vault_secret_key = excluded.vault_secret_key,
                        user_agent = excluded.user_agent,
                        max_connections = excluded.max_connections,
                        allow_private_ip = excluded.allow_private_ip,
                        refresh_interval_secs = excluded.refresh_interval_secs,
                        filter_groups_json = excluded.filter_groups_json,
                        max_streams_cap = excluded.max_streams_cap,
                        account_status = excluded.account_status,
                        account_expires_at = excluded.account_expires_at,
                        upstream_max_conns = excluded.upstream_max_conns,
                        last_sync_at = excluded.last_sync_at,
                        last_sync_streams = excluded.last_sync_streams,
                        last_error = excluded.last_error,
                        sync_vod = excluded.sync_vod,
                        sync_series = excluded.sync_series,
                        filter_vod_categories_json = excluded.filter_vod_categories_json,
                        filter_series_categories_json = excluded.filter_series_categories_json,
                        dvr_preempt_live = excluded.dvr_preempt_live,
                        default_stream_format = excluded.default_stream_format,
                        updated_at = excluded.updated_at",
                    params![
                        row.id,
                        row.name,
                        row.kind,
                        i64::from(row.enabled),
                        row.priority,
                        row.host_hint,
                        row.vault_secret_key,
                        row.user_agent,
                        row.max_connections.max(1),
                        i64::from(row.allow_private_ip),
                        row.refresh_interval_secs,
                        row.filter_groups_json,
                        row.max_streams_cap,
                        row.account_status,
                        row.account_expires_at,
                        row.upstream_max_conns,
                        row.last_sync_at,
                        row.last_sync_streams,
                        row.last_error,
                        i64::from(row.sync_vod),
                        i64::from(row.sync_series),
                        row.filter_vod_categories_json,
                        row.filter_series_categories_json,
                        i64::from(row.dvr_preempt_live),
                        row.default_stream_format,
                        row.created_at,
                        row.updated_at,
                    ],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            }

            for row in &snap.pre_groups {
                let xc_id = match row.xc_category_id {
                    Some(v) => Some(v),
                    None => {
                        let existing: Option<i64> = tx
                            .query_row(
                                "SELECT xc_category_id FROM livetv_channel_groups WHERE id = ?1",
                                params![row.id],
                                |r| r.get(0),
                            )
                            .optional()
                            .map_err(|e| MonarrError::Database(e.to_string()))?
                            .flatten();
                        if let Some(v) = existing {
                            Some(v)
                        } else {
                            let max_id: i64 = tx
                                .query_row(
                                    "SELECT COALESCE(MAX(xc_category_id), 0) FROM livetv_channel_groups",
                                    [],
                                    |r| r.get(0),
                                )
                                .map_err(|e| MonarrError::Database(e.to_string()))?;
                            Some(max_id + 1)
                        }
                    }
                };
                tx.execute(
                    "INSERT INTO livetv_channel_groups (
                        id, xc_category_id, name, sort_order, hidden, is_adult, created_at, updated_at
                     ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8)
                     ON CONFLICT(id) DO UPDATE SET
                        xc_category_id = COALESCE(excluded.xc_category_id, livetv_channel_groups.xc_category_id),
                        name = excluded.name,
                        sort_order = excluded.sort_order,
                        hidden = excluded.hidden,
                        is_adult = excluded.is_adult,
                        updated_at = excluded.updated_at",
                    params![
                        row.id,
                        xc_id,
                        row.name,
                        row.sort_order,
                        i64::from(row.hidden),
                        i64::from(row.is_adult),
                        row.created_at,
                        row.updated_at,
                    ],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            }

            for row in &snap.pre_channels {
                let xc_id = match row.xc_stream_id {
                    Some(v) => Some(v),
                    None => {
                        let existing: Option<i64> = tx
                            .query_row(
                                "SELECT xc_stream_id FROM livetv_channels WHERE id = ?1",
                                params![row.id],
                                |r| r.get(0),
                            )
                            .optional()
                            .map_err(|e| MonarrError::Database(e.to_string()))?
                            .flatten();
                        if let Some(v) = existing {
                            Some(v)
                        } else {
                            let max_id: i64 = tx
                                .query_row(
                                    "SELECT COALESCE(MAX(xc_stream_id), 0) FROM livetv_channels",
                                    [],
                                    |r| r.get(0),
                                )
                                .map_err(|e| MonarrError::Database(e.to_string()))?;
                            Some(max_id + 1)
                        }
                    }
                };
                tx.execute(
                    "INSERT INTO livetv_channels (
                        id, xc_stream_id, channel_number, name, slug, group_id, logo_url_hint,
                        logo_cache_key, epg_channel_id, epg_match_mode, dummy_epg_block_mins,
                        timeshift_mins, stream_profile_id, is_hd, is_favorite, catchup_mode,
                        catchup_days, catchup_source_template, enabled, created_at, updated_at
                     ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21)
                     ON CONFLICT(id) DO UPDATE SET
                        xc_stream_id = COALESCE(excluded.xc_stream_id, livetv_channels.xc_stream_id),
                        channel_number = excluded.channel_number,
                        name = excluded.name,
                        slug = excluded.slug,
                        group_id = excluded.group_id,
                        logo_url_hint = excluded.logo_url_hint,
                        logo_cache_key = excluded.logo_cache_key,
                        epg_channel_id = excluded.epg_channel_id,
                        epg_match_mode = excluded.epg_match_mode,
                        dummy_epg_block_mins = excluded.dummy_epg_block_mins,
                        timeshift_mins = excluded.timeshift_mins,
                        stream_profile_id = excluded.stream_profile_id,
                        is_hd = excluded.is_hd,
                        is_favorite = excluded.is_favorite,
                        catchup_mode = excluded.catchup_mode,
                        catchup_days = excluded.catchup_days,
                        catchup_source_template = excluded.catchup_source_template,
                        enabled = excluded.enabled,
                        updated_at = excluded.updated_at",
                    params![
                        row.id,
                        xc_id,
                        row.channel_number,
                        row.name,
                        row.slug,
                        row.group_id,
                        row.logo_url_hint,
                        row.logo_cache_key,
                        row.epg_channel_id,
                        row.epg_match_mode,
                        row.dummy_epg_block_mins,
                        row.timeshift_mins,
                        row.stream_profile_id,
                        i64::from(row.is_hd),
                        i64::from(row.is_favorite),
                        row.catchup_mode,
                        row.catchup_days,
                        row.catchup_source_template,
                        i64::from(row.enabled),
                        row.created_at,
                        row.updated_at,
                    ],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            }

            for row in &snap.pre_epg_sources {
                tx.execute(
                    "INSERT INTO livetv_epg_sources (
                        id, name, kind, source_id, vault_secret_key, url_hint, priority,
                        refresh_interval_secs, retention_past_hours, retention_future_hours,
                        ingest_matched_only, allow_private_ip, enabled, etag, last_modified,
                        last_sync_at, last_channel_count, last_programme_count, last_error,
                        created_at, updated_at
                     ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21)
                     ON CONFLICT(id) DO UPDATE SET
                        name = excluded.name,
                        kind = excluded.kind,
                        source_id = excluded.source_id,
                        vault_secret_key = excluded.vault_secret_key,
                        url_hint = excluded.url_hint,
                        priority = excluded.priority,
                        refresh_interval_secs = excluded.refresh_interval_secs,
                        retention_past_hours = excluded.retention_past_hours,
                        retention_future_hours = excluded.retention_future_hours,
                        ingest_matched_only = excluded.ingest_matched_only,
                        allow_private_ip = excluded.allow_private_ip,
                        enabled = excluded.enabled,
                        etag = excluded.etag,
                        last_modified = excluded.last_modified,
                        last_sync_at = excluded.last_sync_at,
                        last_channel_count = excluded.last_channel_count,
                        last_programme_count = excluded.last_programme_count,
                        last_error = excluded.last_error,
                        updated_at = excluded.updated_at",
                    params![
                        row.id,
                        row.name,
                        row.kind,
                        row.source_id,
                        row.vault_secret_key,
                        row.url_hint,
                        row.priority,
                        row.refresh_interval_secs,
                        row.retention_past_hours,
                        row.retention_future_hours,
                        i64::from(row.ingest_matched_only),
                        i64::from(row.allow_private_ip),
                        i64::from(row.enabled),
                        row.etag,
                        row.last_modified,
                        row.last_sync_at,
                        row.last_channel_count,
                        row.last_programme_count,
                        row.last_error,
                        row.created_at,
                        row.updated_at,
                    ],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            }

            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(removed_vault)
        })
        .await?;

    Ok(DispatcharrRollbackOutcome {
        snapshot_id: snapshot_id.to_string(),
        restored_sources,
        restored_groups,
        restored_channels,
        restored_epg_sources,
        removed_vault_keys,
    })
}

/// Helper to construct a baseline `DiscoveredApp` for a manual Dispatcharr `:9191` target.
pub fn new_dispatcharr_discovered_app(id: &str, base_url: &str) -> DiscoveredApp {
    let normalized_url = scrub_dispatcharr_base_url(base_url);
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
        assert!(harvest.secrets.iter().any(|s| s.vault_key
            == "livetv.source.disp-dispatcharr-main-src-1"
            && s.value.expose_secret().contains(M3U_SECRET)));
        assert!(harvest.secrets.iter().any(|s| s.vault_key
            == "livetv.source.disp-dispatcharr-main-src-2"
            && s.value.expose_secret().contains(XC_PASS)));
        assert!(harvest
            .secrets
            .iter()
            .any(|s| s.vault_key == "livetv.epg.disp-dispatcharr-main-epg-20"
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
            sync_vod: true,
            sync_series: true,
            filter_vod_categories_json: "[]".into(),
            filter_series_categories_json: "[]".into(),
            dvr_preempt_live: true,
            default_stream_format: "ts".into(),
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
            .get_vault_secret_blob("livetv.source.disp-dispatcharr-main-src-2")
            .await
            .unwrap()
            .expect("xc vault secret");
        let xc_open = vault
            .open(
                "livetv.source.disp-dispatcharr-main-src-2",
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
            .get_vault_secret_blob("livetv.source.disp-dispatcharr-main-src-2")
            .await
            .unwrap()
            .is_none());

        server.abort();
    }

    #[tokio::test]
    async fn harvest_dispatcharr_api_blocks_metadata_ssrf_and_refuses_redirects() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let mut app = new_dispatcharr_discovered_app("da-meta", "http://169.254.169.254");
        let err = harvest_dispatcharr_api("http://169.254.169.254", None, &mut app)
            .await
            .err()
            .expect("metadata IP must be rejected");
        assert!(
            matches!(err, MonarrError::Policy(_)),
            "expected Policy error for metadata SSRF, got {err:?}"
        );

        let trap_hit = Arc::new(AtomicBool::new(false));
        let trap_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let trap_addr = trap_listener.local_addr().unwrap();
        let trap_flag = Arc::clone(&trap_hit);
        let trap_srv = tokio::spawn(async move {
            if let Ok((mut s, _)) = trap_listener.accept().await {
                trap_flag.store(true, Ordering::SeqCst);
                let mut buf = [0u8; 512];
                let _ = s.read(&mut buf).await;
                let _ = s
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n[]")
                    .await;
            }
        });

        let redir_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let redir_addr = redir_listener.local_addr().unwrap();
        let redir_srv = tokio::spawn(async move {
            if let Ok((mut s, _)) = redir_listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = s.read(&mut buf).await;
                let resp = format!(
                    "HTTP/1.1 302 Found\r\nLocation: http://{trap_addr}/stolen\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = s.write_all(resp.as_bytes()).await;
            }
        });

        let base = format!("http://{redir_addr}");
        let mut redir_app = new_dispatcharr_discovered_app("da-redir", &base);
        let creds = DispatcharrCredentials::bearer("secret-dispatcharr-bearer");
        let redir_err = harvest_dispatcharr_api(&base, Some(&creds), &mut redir_app)
            .await
            .err()
            .expect("302 redirect must be refused");
        assert!(
            matches!(redir_err, MonarrError::Policy(_)),
            "expected Policy refusal on redirect, got {redir_err:?}"
        );
        assert!(
            !trap_hit.load(Ordering::SeqCst),
            "redirect target must NEVER be contacted or receive Authorization header"
        );
        redir_srv.abort();
        trap_srv.abort();
    }

    #[tokio::test]
    async fn rollback_dispatcharr_import_is_atomic_on_db_failure() {
        let db = Database::open_in_memory().unwrap();
        let vault = SecretVault::ephemeral();
        let now = Utc::now();
        let now_s = now.to_rfc3339();

        db.upsert_livetv_source(&LiveTvSourceRow {
            id: "added-src-atomic".into(),
            name: "Added Source".into(),
            kind: "m3u".into(),
            enabled: true,
            priority: 10,
            host_hint: None,
            vault_secret_key: Some("livetv.source.added-src-atomic".into()),
            user_agent: None,
            max_connections: 1,
            allow_private_ip: false,
            refresh_interval_secs: 3600,
            filter_groups_json: "[]".into(),
            max_streams_cap: 1000,
            account_status: None,
            account_expires_at: None,
            upstream_max_conns: None,
            last_sync_at: None,
            last_sync_streams: 0,
            last_error: None,
            sync_vod: true,
            sync_series: true,
            filter_vod_categories_json: "[]".into(),
            filter_series_categories_json: "[]".into(),
            dvr_preempt_live: true,
            default_stream_format: "ts".into(),
            created_at: now_s.clone(),
            updated_at: now_s.clone(),
        })
        .await
        .unwrap();
        let (ct, nonce) = vault
            .seal("livetv.source.added-src-atomic", "secret")
            .unwrap();
        db.upsert_vault_secret(
            "livetv.source.added-src-atomic",
            &ct,
            &nonce,
            "Added Source",
            "sealed:test",
        )
        .await
        .unwrap();

        db.upsert_transition_session(&TransitionSessionRow {
            id: "sess-atomic".into(),
            phase: TransitionPhase::ShadowSynced.as_str().into(),
            discovery_json: json!({}),
            topology_json: json!({}),
            plan_json: json!({}),
            parity_json: Value::Null,
            cutover_domains: vec!["live_tv".into()],
            last_error: None,
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();

        // Snapshot deletes added-src-atomic + its vault key, then tries to restore a channel
        // referencing a non-existent group_id (triggers SQLite FOREIGN KEY failure).
        let bad_snap = DispatcharrRollbackSnapshot {
            kind: "dispatcharr_livetv_import_v1".into(),
            pre_sources: Vec::new(),
            pre_groups: Vec::new(),
            pre_channels: vec![LiveTvChannelRow {
                id: "broken-ch".into(),
                xc_stream_id: Some(1),
                channel_number: Some(1.0),
                name: "Broken".into(),
                slug: "broken".into(),
                group_id: Some("missing-group-fk".into()),
                logo_url_hint: None,
                logo_cache_key: None,
                epg_channel_id: None,
                epg_match_mode: "auto".into(),
                dummy_epg_block_mins: 240,
                timeshift_mins: 0,
                stream_profile_id: None,
                is_hd: true,
                is_favorite: false,
                catchup_mode: None,
                catchup_days: 0,
                catchup_source_template: None,
                enabled: true,
                created_at: now_s.clone(),
                updated_at: now_s,
            }],
            pre_epg_sources: Vec::new(),
            added_source_ids: vec!["added-src-atomic".into()],
            added_group_ids: Vec::new(),
            added_channel_ids: Vec::new(),
            added_epg_source_ids: Vec::new(),
            added_vault_keys: vec!["livetv.source.added-src-atomic".into()],
            overwritten_vault_rows: Vec::new(),
        };
        db.insert_transition_snapshot(&TransitionSnapshotRow {
            id: "snap-atomic-fail".into(),
            session_id: "sess-atomic".into(),
            label: "atomic-test".into(),
            config_overlay_json: serde_json::to_value(&bad_snap).unwrap(),
            modules_json: json!(["live_tv"]),
            db_backup_path: None,
            created_at: now,
        })
        .await
        .unwrap();

        let res = rollback_dispatcharr_import(&db, "snap-atomic-fail").await;
        assert!(res.is_err(), "expected FK violation error during rollback");
        // Both the newly added source and vault key MUST still exist (entire transaction rolled back).
        assert_eq!(db.list_livetv_sources().await.unwrap().len(), 1);
        assert!(db
            .get_vault_secret_blob("livetv.source.added-src-atomic")
            .await
            .unwrap()
            .is_some());
    }
}
