//! Durable SQLite `ControlPlane` extensions for Seerr v1 compatibility and
//! Prowlarr custom filters / command history.

use super::*;
use chrono::Utc;
use monarr_db::rusqlite::{params, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};

const PROWLARR_FILTERS_KV_PREFIX: &str = "prowlarr.custom_filters.v1.";
const PROWLARR_COMMANDS_KV_KEY: &str = "prowlarr.commands.v1";
const PROWLARR_MAX_FILTERS_PER_PRINCIPAL: usize = 64;
const PROWLARR_MAX_COMMANDS: usize = 256;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct ProwlarrFilterBucket {
    next_id: i64,
    items: Vec<Value>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct ProwlarrCommandBucket {
    next_id: u64,
    items: Vec<Value>,
}

#[cfg(feature = "requests")]
fn request_title_kind(payload: &Value) -> Result<MediaKind> {
    let mut kind = None;
    for key in ["mediaType", "media_type", "kind"] {
        if let Some(value) = payload.get(key) {
            let next = match value
                .as_str()
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase()
                .as_str()
            {
                "movie" => MediaKind::Movie,
                "tv" => MediaKind::Tv,
                _ => return Err(MonarrError::Parse("mediaType must be movie or tv".into())),
            };
            if kind.is_some_and(|previous| previous != next) {
                return Err(MonarrError::Parse("conflicting title types".into()));
            }
            kind = Some(next);
        }
    }
    kind.ok_or_else(|| MonarrError::Parse("mediaType is required".into()))
}

fn db_err(e: monarr_db::rusqlite::Error) -> MonarrError {
    MonarrError::Database(e.to_string())
}

fn load_kv_json_tx(conn: &monarr_db::rusqlite::Connection, key: &str) -> Result<Option<Value>> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT value_json FROM kv_settings WHERE key = ?1",
            params![key],
            |r| r.get(0),
        )
        .optional()
        .map_err(db_err)?;
    match raw {
        None => Ok(None),
        Some(s) => serde_json::from_str(&s)
            .map(Some)
            .map_err(|e| MonarrError::Database(format!("corrupt kv_settings '{key}': {e}"))),
    }
}

fn upsert_kv_tx(
    conn: &monarr_db::rusqlite::Connection,
    key: &str,
    value: &Value,
    now_s: &str,
) -> Result<()> {
    let serialized =
        serde_json::to_string(value).map_err(|e| MonarrError::Internal(e.to_string()))?;
    conn.execute(
        "INSERT INTO kv_settings (key, value_json, updated_at)
         VALUES (?1, ?2, ?3)
         ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json, updated_at = excluded.updated_at",
        params![key, serialized, now_s],
    )
    .map_err(db_err)?;
    Ok(())
}

fn validate_principal_key(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 128 || trimmed.chars().any(char::is_control) {
        return Err(MonarrError::Parse(
            "principal_key must be 1..=128 printable characters".into(),
        ));
    }
    Ok(trimmed.to_string())
}

#[cfg(feature = "requests")]
pub(super) fn merge_request_edit_metadata_into_value(
    val: &mut Value,
    meta: &monarr_arr::ops::seerr::RequestEditMetadata,
) {
    let Some(obj) = val.as_object_mut() else {
        return;
    };
    if let Some(sid) = meta.server_id {
        obj.insert("server_id".into(), json!(sid));
    }
    if let Some(ref tags) = meta.tags {
        obj.insert("tags".into(), json!(tags));
    }
    if let Some(pid) = meta.profile_id {
        obj.insert("profile_id".into(), json!(pid));
    }
}

#[cfg(feature = "requests")]
fn seerr_media_status_from_catalog(raw: &str) -> i64 {
    match raw.trim().to_ascii_lowercase().as_str() {
        "available" => 5,
        "partially_available" | "partial" => 4,
        "processing" | "approved" | "wanted" => 3,
        "pending" => 2,
        _ => 1,
    }
}

#[cfg(feature = "requests")]
fn extract_tmdb_id_from_external(ext: Option<&str>) -> Option<u64> {
    let s = ext?.trim();
    s.strip_prefix("tmdb:")
        .and_then(|d| d.parse::<u64>().ok())
        .or_else(|| s.parse::<u64>().ok())
}

impl MonarrRuntime {
    // =========================================================================
    // Prowlarr Durable Custom Filters & Command History (`kv_settings`)
    // =========================================================================

    pub(super) async fn cp_prowlarr_custom_filters_list(
        &self,
        principal_key: &str,
    ) -> Result<Value> {
        self.gate(ModuleId::Indexers)?;
        let pk = validate_principal_key(principal_key)?;
        let key = format!("{PROWLARR_FILTERS_KV_PREFIX}{pk}");
        let items = self
            .db
            .with_conn(move |conn| {
                let Some(val) = load_kv_json_tx(conn, &key)? else {
                    return Ok(Vec::new());
                };
                let bucket: ProwlarrFilterBucket = serde_json::from_value(val).map_err(|e| {
                    MonarrError::Database(format!("corrupt prowlarr custom filters: {e}"))
                })?;
                Ok(bucket.items)
            })
            .await?;
        Ok(Value::Array(items))
    }

    pub(super) async fn cp_prowlarr_custom_filter_upsert(
        &self,
        principal_key: &str,
        id: Option<i64>,
        filter: Value,
    ) -> Result<Value> {
        self.gate(ModuleId::Indexers)?;
        self.ensure_mutations_allowed("prowlarr_custom_filter_upsert")
            .await?;
        let pk = validate_principal_key(principal_key)?;
        let Some(mut obj) = filter.as_object().cloned() else {
            return Err(MonarrError::Parse(
                "custom filter payload must be a JSON object".into(),
            ));
        };
        let key = format!("{PROWLARR_FILTERS_KV_PREFIX}{pk}");
        let now_s = Utc::now().to_rfc3339();
        self.db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(db_err)?;
                let mut bucket: ProwlarrFilterBucket = match load_kv_json_tx(&tx, &key)? {
                    Some(val) => serde_json::from_value(val).map_err(|e| {
                        MonarrError::Database(format!("corrupt prowlarr custom filters: {e}"))
                    })?,
                    None => ProwlarrFilterBucket::default(),
                };
                let saved = if let Some(target_id) = id {
                    let Some(slot) = bucket
                        .items
                        .iter_mut()
                        .find(|item| item.get("id").and_then(Value::as_i64) == Some(target_id))
                    else {
                        return Err(MonarrError::NotFound(format!(
                            "custom filter '{target_id}' not found"
                        )));
                    };
                    obj.insert("id".into(), json!(target_id));
                    let next_val = Value::Object(obj);
                    *slot = next_val.clone();
                    next_val
                } else {
                    if bucket.items.len() >= PROWLARR_MAX_FILTERS_PER_PRINCIPAL {
                        return Err(MonarrError::Policy(format!(
                            "custom filter limit reached (max {PROWLARR_MAX_FILTERS_PER_PRINCIPAL})"
                        )));
                    }
                    bucket.next_id = bucket.next_id.saturating_add(1).max(1);
                    let new_id = bucket.next_id;
                    obj.insert("id".into(), json!(new_id));
                    let next_val = Value::Object(obj);
                    bucket.items.push(next_val.clone());
                    next_val
                };
                let bucket_val = serde_json::to_value(&bucket)
                    .map_err(|e| MonarrError::Internal(e.to_string()))?;
                upsert_kv_tx(&tx, &key, &bucket_val, &now_s)?;
                tx.commit().map_err(db_err)?;
                Ok(saved)
            })
            .await
    }

    pub(super) async fn cp_prowlarr_custom_filter_delete(
        &self,
        principal_key: &str,
        id: i64,
    ) -> Result<bool> {
        self.gate(ModuleId::Indexers)?;
        self.ensure_mutations_allowed("prowlarr_custom_filter_delete")
            .await?;
        let pk = validate_principal_key(principal_key)?;
        let key = format!("{PROWLARR_FILTERS_KV_PREFIX}{pk}");
        let now_s = Utc::now().to_rfc3339();
        self.db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(db_err)?;
                let mut bucket: ProwlarrFilterBucket = match load_kv_json_tx(&tx, &key)? {
                    Some(val) => serde_json::from_value(val).map_err(|e| {
                        MonarrError::Database(format!("corrupt prowlarr custom filters: {e}"))
                    })?,
                    None => return Ok(false),
                };
                let before = bucket.items.len();
                bucket
                    .items
                    .retain(|item| item.get("id").and_then(Value::as_i64) != Some(id));
                let deleted = bucket.items.len() < before;
                if deleted {
                    let bucket_val = serde_json::to_value(&bucket)
                        .map_err(|e| MonarrError::Internal(e.to_string()))?;
                    upsert_kv_tx(&tx, &key, &bucket_val, &now_s)?;
                }
                tx.commit().map_err(db_err)?;
                Ok(deleted)
            })
            .await
    }

    pub(super) async fn cp_prowlarr_commands_list(&self) -> Result<Value> {
        self.gate(ModuleId::Indexers)?;
        let items = self
            .db
            .with_conn(|conn| {
                let Some(val) = load_kv_json_tx(conn, PROWLARR_COMMANDS_KV_KEY)? else {
                    return Ok(Vec::new());
                };
                let bucket: ProwlarrCommandBucket = serde_json::from_value(val).map_err(|e| {
                    MonarrError::Database(format!("corrupt prowlarr commands: {e}"))
                })?;
                Ok(bucket.items)
            })
            .await?;
        Ok(Value::Array(items))
    }

    pub(super) async fn cp_prowlarr_command_get(&self, id: u64) -> Result<Option<Value>> {
        self.gate(ModuleId::Indexers)?;
        self.db
            .with_conn(move |conn| {
                let Some(val) = load_kv_json_tx(conn, PROWLARR_COMMANDS_KV_KEY)? else {
                    return Ok(None);
                };
                let bucket: ProwlarrCommandBucket = serde_json::from_value(val).map_err(|e| {
                    MonarrError::Database(format!("corrupt prowlarr commands: {e}"))
                })?;
                Ok(bucket
                    .items
                    .into_iter()
                    .find(|item| item.get("id").and_then(Value::as_u64) == Some(id)))
            })
            .await
    }

    pub(super) async fn cp_prowlarr_command_record(&self, entry: Value) -> Result<Value> {
        self.gate(ModuleId::Indexers)?;
        self.ensure_mutations_allowed("prowlarr_command_record")
            .await?;
        let Some(mut obj) = entry.as_object().cloned() else {
            return Err(MonarrError::Parse(
                "prowlarr command payload must be a JSON object".into(),
            ));
        };
        let now_s = Utc::now().to_rfc3339();
        self.db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(db_err)?;
                let mut bucket: ProwlarrCommandBucket =
                    match load_kv_json_tx(&tx, PROWLARR_COMMANDS_KV_KEY)? {
                        Some(val) => serde_json::from_value(val).map_err(|e| {
                            MonarrError::Database(format!("corrupt prowlarr commands: {e}"))
                        })?,
                        None => ProwlarrCommandBucket::default(),
                    };
                bucket.next_id = bucket.next_id.saturating_add(1).max(1);
                let new_id = bucket.next_id;
                obj.insert("id".into(), json!(new_id));
                let saved = Value::Object(obj);
                bucket.items.push(saved.clone());
                if bucket.items.len() > PROWLARR_MAX_COMMANDS {
                    let drop_n = bucket.items.len() - PROWLARR_MAX_COMMANDS;
                    bucket.items.drain(0..drop_n);
                }
                let bucket_val = serde_json::to_value(&bucket)
                    .map_err(|e| MonarrError::Internal(e.to_string()))?;
                upsert_kv_tx(&tx, PROWLARR_COMMANDS_KV_KEY, &bucket_val, &now_s)?;
                tx.commit().map_err(db_err)?;
                Ok(saved)
            })
            .await
    }

    pub(super) async fn cp_prowlarr_command_delete(&self, id: u64) -> Result<bool> {
        self.gate(ModuleId::Indexers)?;
        self.ensure_mutations_allowed("prowlarr_command_delete")
            .await?;
        let now_s = Utc::now().to_rfc3339();
        self.db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(db_err)?;
                let mut bucket: ProwlarrCommandBucket =
                    match load_kv_json_tx(&tx, PROWLARR_COMMANDS_KV_KEY)? {
                        Some(val) => serde_json::from_value(val).map_err(|e| {
                            MonarrError::Database(format!("corrupt prowlarr commands: {e}"))
                        })?,
                        None => return Ok(false),
                    };
                let before = bucket.items.len();
                bucket
                    .items
                    .retain(|item| item.get("id").and_then(Value::as_u64) != Some(id));
                let deleted = bucket.items.len() < before;
                if deleted {
                    let bucket_val = serde_json::to_value(&bucket)
                        .map_err(|e| MonarrError::Internal(e.to_string()))?;
                    upsert_kv_tx(&tx, PROWLARR_COMMANDS_KV_KEY, &bucket_val, &now_s)?;
                }
                tx.commit().map_err(db_err)?;
                Ok(deleted)
            })
            .await
    }
}

#[cfg(feature = "requests")]
fn extract_opt_str(val: &Value, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|k| {
        val.get(*k)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
    })
}

#[cfg(feature = "requests")]
fn validate_test_loopback_ext_url(raw: &str) -> Option<String> {
    if !cfg!(test) || raw.contains('@') || raw.contains('?') || raw.contains('#') {
        return None;
    }
    let parsed = monarr_kernel::http::validate_http_url_with_policy(
        raw,
        monarr_kernel::IpScopePolicy::AllowPrivateButBlockMetadata,
    )
    .ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return None;
    }
    let host_raw = parsed.host_str()?;
    let ip: std::net::IpAddr = host_raw
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse()
        .ok()?;
    if !ip.is_loopback() {
        return None;
    }
    let port = parsed.port().filter(|&p| p > 0)?;
    if parsed.path() != "/" || parsed.query().is_some() || parsed.fragment().is_some() {
        return None;
    }
    let host_str = match ip {
        std::net::IpAddr::V4(v4) => v4.to_string(),
        std::net::IpAddr::V6(v6) => format!("[{v6}]"),
    };
    Some(format!("{}://{}:{port}", parsed.scheme(), host_str))
}

#[cfg(feature = "requests")]
fn resolve_ext_plex_tv_base_url(raw_override: Option<&Value>) -> Result<(String, bool)> {
    let Some(val) = raw_override.filter(|v| !v.is_null()) else {
        return Ok((monarr_plex::auth::DEFAULT_PLEX_TV_BASE.to_string(), false));
    };
    let raw = val
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            MonarrError::Policy("untrusted plex_tv_base_url override is not allowed".into())
        })?;
    if raw.strip_suffix('/').unwrap_or(raw) == monarr_plex::auth::DEFAULT_PLEX_TV_BASE {
        return Ok((monarr_plex::auth::DEFAULT_PLEX_TV_BASE.to_string(), false));
    }
    if let Some(loopback) = validate_test_loopback_ext_url(raw) {
        return Ok((loopback, true));
    }
    Err(MonarrError::Policy(
        "untrusted plex_tv_base_url override is not allowed".into(),
    ))
}

#[cfg(feature = "requests")]
fn validate_jellyfin_base_url(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return Err(MonarrError::Parse(
            "valid jellyfin 'hostname' is required".into(),
        ));
    }
    let parsed = monarr_kernel::http::validate_http_url_with_policy(
        trimmed,
        monarr_kernel::IpScopePolicy::AllowPrivateButBlockMetadata,
    )?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(MonarrError::Policy(
            "jellyfin hostname must not embed credentials".into(),
        ));
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err(MonarrError::Parse(
            "jellyfin hostname must not include query or fragment".into(),
        ));
    }
    let path = parsed.path().trim_end_matches('/');
    let host = parsed
        .host_str()
        .ok_or_else(|| MonarrError::Parse("jellyfin hostname missing host".into()))?;
    let port_part = parsed.port().map(|p| format!(":{p}")).unwrap_or_default();
    Ok(format!(
        "{}://{}{}{}",
        parsed.scheme(),
        host,
        port_part,
        path
    ))
}

#[cfg(feature = "requests")]
impl MonarrRuntime {
    // =========================================================================
    // Seerr v1 Durable SQLite Request, Issue, Auth, Settings & Compat Methods
    // =========================================================================

    pub(super) async fn cp_seerr_edit_request(
        &self,
        request_id: &str,
        patch: Value,
    ) -> Result<Value> {
        self.gate(ModuleId::Requests)?;
        self.ensure_mutations_allowed("seerr_edit_request").await?;
        let Some(obj) = patch.as_object() else {
            return Err(MonarrError::Parse(
                "request edit payload must be a JSON object".into(),
            ));
        };
        let existing =
            self.seerr.get_request(request_id).await?.ok_or_else(|| {
                MonarrError::NotFound(format!("request '{request_id}' not found"))
            })?;

        let is_privileged_editor = obj
            .get("is_privileged_editor")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let editor_user_id = obj
            .get("editor_user_id")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);

        let expected_revision = match obj.get("expected_revision").and_then(Value::as_str) {
            Some(ts) => chrono::DateTime::parse_from_rfc3339(ts)
                .map(|dt| dt.with_timezone(&Utc))
                .map_err(|_| MonarrError::Parse("invalid 'expected_revision' timestamp".into()))?,
            None => existing.updated_at,
        };

        let season_numbers = match obj.get("seasons") {
            None | Some(Value::Null) => None,
            Some(Value::Array(arr)) => {
                let mut parsed = Vec::with_capacity(arr.len());
                for item in arr {
                    // Discover and the request engine use season 0 for TV specials.
                    let sn = item
                        .as_i64()
                        .and_then(|n| i32::try_from(n).ok())
                        .filter(|&n| n >= 0)
                        .ok_or_else(|| {
                            MonarrError::Parse(
                                "Use whole season numbers starting at 0 for specials.".into(),
                            )
                        })?;
                    parsed.push(sn);
                }
                Some(Some(parsed))
            }
            Some(_) => {
                return Err(MonarrError::Parse(
                    "Expected a list of season numbers. Use 0 for specials.".into(),
                ));
            }
        };

        let is_4k = match obj.get("is4k").or_else(|| obj.get("is_4k")) {
            None | Some(Value::Null) => None,
            Some(Value::Bool(b)) => Some(*b),
            Some(_) => {
                return Err(MonarrError::Parse(
                    "invalid 'is4k' field; expected boolean".into(),
                ));
            }
        };

        let profile_id = match obj.get("profileId").or_else(|| obj.get("profile_id")) {
            None | Some(Value::Null) => None,
            Some(v) => Some(v.as_i64().filter(|&n| n > 0).ok_or_else(|| {
                MonarrError::Parse("invalid 'profileId'; expected positive integer".into())
            })?),
        };
        let quality_profile = match obj
            .get("qualityProfile")
            .or_else(|| obj.get("quality_profile"))
        {
            None | Some(Value::Null) => profile_id.map(|pid| Some(format!("profile:{pid}"))),
            Some(Value::String(s)) => {
                let t = s.trim();
                if t.is_empty() {
                    Some(None)
                } else {
                    Some(Some(t.to_string()))
                }
            }
            Some(_) => {
                return Err(MonarrError::Parse(
                    "invalid 'qualityProfile'; expected string".into(),
                ));
            }
        };

        let root_path = match obj.get("rootFolder").or_else(|| obj.get("root_path")) {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(Some(s.trim().to_string())),
            Some(_) => {
                return Err(MonarrError::Parse(
                    "invalid 'rootFolder'; expected string".into(),
                ));
            }
        };

        let note = match obj.get("note") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(Some(s.trim().to_string())),
            Some(_) => {
                return Err(MonarrError::Parse("invalid 'note'; expected string".into()));
            }
        };

        let server_id = match obj.get("serverId").or_else(|| obj.get("server_id")) {
            None | Some(Value::Null) => None,
            Some(v) => {
                if !is_privileged_editor {
                    return Err(MonarrError::Policy(
                        "forbidden: serverId override requires manager or admin permission".into(),
                    ));
                }
                Some(v.as_i64().filter(|&n| n >= 0).ok_or_else(|| {
                    MonarrError::Parse("invalid 'serverId'; expected non-negative integer".into())
                })?)
            }
        };

        let tags = match obj.get("tags") {
            None | Some(Value::Null) => None,
            Some(Value::Array(arr)) => {
                if !is_privileged_editor {
                    return Err(MonarrError::Policy(
                        "forbidden: tags override requires manager or admin permission".into(),
                    ));
                }
                let mut out = Vec::with_capacity(arr.len());
                for item in arr {
                    let tid = item.as_i64().filter(|&n| n > 0).ok_or_else(|| {
                        MonarrError::Parse("tags must contain only positive integers".into())
                    })?;
                    out.push(tid);
                }
                Some(out)
            }
            Some(_) => {
                return Err(MonarrError::Parse(
                    "invalid 'tags' field; expected array of positive integers".into(),
                ));
            }
        };

        let updated = self
            .seerr
            .edit_request(
                request_id,
                monarr_arr::ops::seerr::EditRequestInput {
                    expected_revision,
                    editor_user_id,
                    is_privileged_editor,
                    season_numbers,
                    is_4k,
                    quality_profile,
                    root_path,
                    note,
                },
            )
            .await?;

        let meta = if server_id.is_some() || tags.is_some() || profile_id.is_some() {
            Some(
                self.seerr
                    .set_request_edit_metadata_full(&updated.id, server_id, tags, profile_id)
                    .await?,
            )
        } else {
            self.seerr.get_request_edit_metadata(&updated.id).await?
        };

        let mut val =
            serde_json::to_value(updated).map_err(|e| MonarrError::Internal(e.to_string()))?;
        if let Some(ref m) = meta {
            merge_request_edit_metadata_into_value(&mut val, m);
        }
        Ok(val)
    }

    pub(super) async fn cp_seerr_retry_request(
        &self,
        request_id: &str,
        opts: Value,
    ) -> Result<Value> {
        self.gate(ModuleId::Requests)?;
        self.ensure_mutations_allowed("seerr_retry_request").await?;
        let parsed: monarr_arr::ops::seerr::ApproveRequestOptions =
            serde_json::from_value(opts).unwrap_or_default();
        let rec = self.seerr.retry_request(request_id, parsed).await?;
        let meta = self.seerr.get_request_edit_metadata(&rec.id).await?;
        let mut val =
            serde_json::to_value(rec).map_err(|e| MonarrError::Internal(e.to_string()))?;
        if let Some(ref m) = meta {
            merge_request_edit_metadata_into_value(&mut val, m);
        }
        Ok(val)
    }

    pub(super) async fn cp_seerr_delete_issue(&self, issue_id: &str) -> Result<bool> {
        self.gate(ModuleId::Requests)?;
        self.ensure_mutations_allowed("seerr_delete_issue").await?;
        self.seerr.issues().delete_issue(issue_id).await
    }

    pub(super) async fn cp_seerr_get_issue_comment(
        &self,
        comment_id: &str,
        actor_user_id: Option<&str>,
        is_privileged: bool,
    ) -> Result<Option<Value>> {
        self.gate(ModuleId::Requests)?;
        let Some(cmt) = self
            .seerr
            .issues()
            .get_comment(comment_id, actor_user_id, is_privileged)
            .await?
        else {
            return Ok(None);
        };
        serde_json::to_value(cmt)
            .map(Some)
            .map_err(|e| MonarrError::Internal(e.to_string()))
    }

    pub(super) async fn cp_seerr_update_issue_comment(
        &self,
        comment_id: &str,
        body: &str,
        actor_user_id: Option<&str>,
        is_privileged: bool,
    ) -> Result<Value> {
        self.gate(ModuleId::Requests)?;
        self.ensure_mutations_allowed("seerr_update_issue_comment")
            .await?;
        let updated = self
            .seerr
            .issues()
            .update_comment(comment_id, body, actor_user_id, is_privileged)
            .await?;
        serde_json::to_value(updated).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    pub(super) async fn cp_seerr_delete_issue_comment(
        &self,
        comment_id: &str,
        actor_user_id: Option<&str>,
        is_privileged: bool,
    ) -> Result<bool> {
        self.gate(ModuleId::Requests)?;
        self.ensure_mutations_allowed("seerr_delete_issue_comment")
            .await?;
        self.seerr
            .issues()
            .delete_comment(comment_id, actor_user_id, is_privileged)
            .await
    }

    pub(super) async fn cp_seerr_authenticate_plex(&self, req: Value) -> Result<Value> {
        self.gate(ModuleId::Requests)?;
        self.ensure_mutations_allowed("seerr_authenticate_plex")
            .await?;

        if req.get("__action").and_then(Value::as_str) == Some("authenticate_jellyfin") {
            return self.cp_seerr_authenticate_jellyfin(&req).await;
        }

        let auth_token = req
            .get("authToken")
            .or_else(|| req.get("auth_token"))
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if auth_token.is_empty()
            || auth_token.len() > 2048
            || auth_token.chars().any(char::is_control)
        {
            return Err(MonarrError::Parse("valid 'authToken' is required".into()));
        }

        let has_explicit_plex_ctx = req
            .get("plexUserId")
            .or_else(|| req.get("plex_user_id"))
            .or_else(|| req.get("plex_tv_base_url"))
            .or_else(|| req.get("serverId"))
            .or_else(|| req.get("serverInstance"))
            .is_some();

        if !has_explicit_plex_ctx {
            if let Some((user, sess)) = self.auth_service.validate_session(auth_token).await? {
                return Ok(json!({
                    "session_id": sess.id,
                    "token": auth_token,
                    "expires_at": sess.expires_at,
                    "user": user,
                }));
            }
        }

        let (tv_base, _allow_loopback) = resolve_ext_plex_tv_base_url(req.get("plex_tv_base_url"))?;
        let configured_mid = self
            .config
            .read()
            .await
            .plex
            .machine_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let requested_sid = extract_opt_str(
            &req,
            &[
                "serverId",
                "serverInstance",
                "server_instance",
                "machineId",
                "machine_id",
            ],
        );
        let server_instance = match (configured_mid, requested_sid) {
            (Some(cfg_mid), Some(req_sid)) if cfg_mid != req_sid => {
                return Err(MonarrError::Policy(
                    "requested Plex server does not match configured server".into(),
                ));
            }
            (Some(cfg_mid), _) => cfg_mid,
            (None, Some(req_sid)) => req_sid,
            (None, None) => {
                return Err(MonarrError::Policy(
                    "invalid plex authentication token".into(),
                ));
            }
        };

        let expected_uid = extract_opt_str(&req, &["plexUserId", "plex_user_id"]);
        let input = self
            .verify_plex_token_identity(
                &tv_base,
                auth_token,
                &server_instance,
                expected_uid.as_deref(),
            )
            .await?;

        let req_cfg = self.config.read().await.arr.requests.clone();
        if !req_cfg.allow_plex_shared_user_login {
            return Err(MonarrError::Policy(
                "Plex shared user login is disabled by arr.requests.allow_plex_shared_user_login"
                    .into(),
            ));
        }
        let has_invite = extract_opt_str(&req, &["inviteCode", "invite_code"]).is_some();
        if req_cfg.require_invite_for_plex_login && !has_invite {
            return Err(MonarrError::Policy(
                "Plex login requires an invite code (arr.requests.require_invite_for_plex_login)"
                    .into(),
            ));
        }

        let (user, sess) = self
            .auth_service
            .authenticate_external(
                input,
                false,
                monarr_arr::ops::seerr::UserRole::Requester,
                None,
                None,
            )
            .await?;
        Ok(json!({
            "session_id": sess.session_id,
            "token": sess.raw_token.expose_secret(),
            "expires_at": sess.expires_at,
            "user": user,
        }))
    }

    async fn cp_seerr_authenticate_jellyfin(&self, req: &Value) -> Result<Value> {
        let username = extract_opt_str(req, &["username"])
            .filter(|s| s.len() <= 128 && !s.chars().any(char::is_control))
            .ok_or_else(|| MonarrError::Parse("valid 'username' is required".into()))?;
        let password = req
            .get("password")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty() && s.len() <= 1024 && !s.chars().any(char::is_control))
            .ok_or_else(|| MonarrError::Parse("valid 'password' is required".into()))?;

        let requested_host = extract_opt_str(req, &["hostname", "serverUrl", "server_url"]);
        let requested_sid =
            extract_opt_str(req, &["serverId", "serverInstance", "server_instance"]);

        let (base_url, expected_sid, allow_auto_create) = self
            .resolve_configured_jellyfin_auth_target(
                requested_host.as_deref(),
                requested_sid.as_deref(),
            )
            .await?;

        let input = self
            .verify_jellyfin_credentials(&base_url, &username, password, expected_sid.as_deref())
            .await?;
        let server_instance = input.server_instance.clone();

        // Fail closed: external logins never auto-promote to Admin.
        let (user, sess) = self
            .auth_service
            .authenticate_external(
                input,
                allow_auto_create,
                monarr_arr::ops::seerr::UserRole::Requester,
                None,
                None,
            )
            .await?;
        Ok(json!({
            "session_id": sess.session_id,
            "token": sess.raw_token.expose_secret(),
            "expires_at": sess.expires_at,
            "server_instance": server_instance,
            "user": user,
        }))
    }

    #[allow(clippy::too_many_arguments)]
    async fn record_password_reset_delivery_audit(
        &self,
        user_id: Option<&str>,
        status: &str,
        channel: &str,
        token_digest: Option<&str>,
        attempt_seq: Option<u64>,
        detail: Option<&str>,
        update_current_summary: bool,
    ) {
        let now = Utc::now();
        let entry = json!({
            "user_id": user_id,
            "status": status,
            "channel": channel,
            "token_digest": token_digest,
            "attempt_seq": attempt_seq,
            "error": detail,
            "recorded_at": now.to_rfc3339(),
        });

        let uid_owned = user_id.map(ToOwned::to_owned);
        let digest_owned = token_digest.map(ToOwned::to_owned);
        let status_owned = status.to_string();
        let entry_tx = entry.clone();
        let now_s = now.to_rfc3339();

        let res = self
            .db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;

                if let Some(ref dig) = digest_owned {
                    let attempt_key = format!("seerr.password_reset.attempt.{dig}");
                    let attempt_s = serde_json::to_string(&entry_tx)
                        .map_err(|e| MonarrError::Internal(e.to_string()))?;
                    tx.execute(
                        "INSERT INTO kv_settings (key, value_json, updated_at)
                         VALUES (?1, ?2, ?3)
                         ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json, updated_at = excluded.updated_at",
                        params![attempt_key, attempt_s, now_s],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                }

                let should_update_summary = if !update_current_summary {
                    false
                } else if status_owned == "held_cleanup_failed" {
                    true
                } else if let Some(ref uid) = uid_owned {
                    let per_user_key = format!("seerr.password_reset.delivery.{uid}");
                    let prev_delivery: Option<Value> = tx
                        .query_row(
                            "SELECT value_json FROM kv_settings WHERE key = ?1",
                            params![per_user_key],
                            |r| r.get::<_, String>(0),
                        )
                        .optional()
                        .map_err(|e| MonarrError::Database(e.to_string()))?
                        .and_then(|s| serde_json::from_str(&s).ok());
                    let prev_held = prev_delivery
                        .as_ref()
                        .and_then(|v| v.get("status").and_then(Value::as_str))
                        == Some("held_cleanup_failed");
                    let prev_seq = prev_delivery
                        .as_ref()
                        .and_then(|v| v.get("attempt_seq").and_then(Value::as_u64));
                    let is_stale_attempt =
                        matches!((attempt_seq, prev_seq), (Some(cur), Some(prev)) if cur < prev);
                    if prev_held || is_stale_attempt {
                        false
                    } else {
                        let idx_key =
                            monarr_arr::ops::seerr::AuthService::password_reset_user_index_kv_key(
                                uid,
                            );
                        let active_hash: Option<String> = tx
                            .query_row(
                                "SELECT value_json FROM kv_settings WHERE key = ?1",
                                params![idx_key],
                                |r| r.get::<_, String>(0),
                            )
                            .optional()
                            .map_err(|e| MonarrError::Database(e.to_string()))?
                            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                            .and_then(|v| v.get("token_hash").and_then(Value::as_str).map(ToOwned::to_owned));

                        match (status_owned.as_str(), digest_owned.as_deref()) {
                            ("sent", Some(dig)) => active_hash.as_deref() == Some(dig),
                            ("failed", Some(_)) => active_hash.is_none(),
                            _ => active_hash.is_none(),
                        }
                    }
                } else {
                    true
                };

                if should_update_summary {
                    let entry_s = serde_json::to_string(&entry_tx)
                        .map_err(|e| MonarrError::Internal(e.to_string()))?;
                    tx.execute(
                        "INSERT INTO kv_settings (key, value_json, updated_at)
                         VALUES ('seerr.password_reset.delivery.latest', ?1, ?2)
                         ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json, updated_at = excluded.updated_at",
                        params![entry_s, now_s],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                    if let Some(ref uid) = uid_owned {
                        let per_user_key = format!("seerr.password_reset.delivery.{uid}");
                        tx.execute(
                            "INSERT INTO kv_settings (key, value_json, updated_at)
                             VALUES (?1, ?2, ?3)
                             ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json, updated_at = excluded.updated_at",
                            params![per_user_key, entry_s, now_s],
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    }
                }

                tx.commit()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await;

        if let Err(e) = res {
            tracing::warn!(
                user_id = ?user_id,
                status,
                "failed to persist password reset delivery audit: {e}"
            );
        }
        let event_kind = match status {
            "sent" => "password_reset.delivery_sent",
            "held_cleanup_failed" => "password_reset.delivery_held",
            _ => "password_reset.delivery_failed",
        };
        self.events
            .publish(monarr_core::MonarrEvent::NotificationDispatched {
                channel: channel.to_string(),
                event_kind: event_kind.to_string(),
                dry_run: false,
                tier: None,
                severity: None,
                at: now,
            });
    }

    pub(super) async fn cp_seerr_request_password_reset(&self, email: &str) -> Result<Value> {
        self.gate(ModuleId::Requests)?;
        self.ensure_mutations_allowed("seerr_request_password_reset")
            .await?;
        let trimmed = email.trim();
        let Some((local, domain)) = trimmed.split_once('@') else {
            return Err(MonarrError::Parse("valid email address is required".into()));
        };
        if trimmed.is_empty()
            || trimmed.len() > 254
            || local.is_empty()
            || domain.is_empty()
            || domain.contains('@')
            || trimmed.chars().any(|c| c.is_whitespace() || c.is_control())
        {
            return Err(MonarrError::Parse("valid email address is required".into()));
        }

        let mut email_cfg = self.config.read().await.email.clone();
        if email_cfg
            .password
            .as_ref()
            .is_none_or(|s| s.expose_secret().trim().is_empty())
        {
            if let Ok(Some(vault_pw)) = self.open_vault_secret_opt("email.password").await {
                if !vault_pw.expose_secret().trim().is_empty() {
                    email_cfg.password = Some(vault_pw);
                }
            }
        }

        let smtp_ready = email_cfg.enabled
            && email_cfg
                .smtp_host
                .as_deref()
                .is_some_and(|h| !h.trim().is_empty())
            && email_cfg.smtp_port > 0
            && email_cfg
                .address
                .as_deref()
                .or(email_cfg.username.as_deref())
                .is_some_and(|s| !s.trim().is_empty())
            && email_cfg
                .password
                .as_ref()
                .is_some_and(|s| !s.expose_secret().is_empty());

        if !smtp_ready {
            let users = self.auth_service.list_users().await?;
            let matches: Vec<_> = users
                .into_iter()
                .filter(|u| {
                    u.enabled
                        && u.email
                            .as_deref()
                            .is_some_and(|e| e.trim().eq_ignore_ascii_case(trimmed))
                })
                .collect();
            if matches.is_empty() {
                return Ok(json!({ "status": "ok" }));
            }
            if matches.len() > 1 {
                self.record_password_reset_delivery_audit(
                    None,
                    "failed",
                    "smtp",
                    None,
                    None,
                    Some("ambiguous account email for password reset"),
                    true,
                )
                .await;
                return Err(MonarrError::Policy(
                    "ambiguous email address for password reset".into(),
                ));
            }
            let uid = &matches[0].id;
            let reason = "password reset email delivery is disabled or unconfigured";
            self.record_password_reset_delivery_audit(
                Some(uid),
                "failed",
                "smtp",
                None,
                None,
                Some(reason),
                true,
            )
            .await;
            tracing::warn!(user_id = %uid, "password reset skipped: {reason}");
            return Err(MonarrError::Config(reason.into()));
        }

        let issued = match self
            .auth_service
            .issue_password_reset_token_for_email(trimmed, 900)
            .await
        {
            Ok(Some(issued)) => issued,
            Ok(None) => return Ok(json!({ "status": "ok" })),
            Err(err) => {
                if matches!(err, MonarrError::Policy(_)) {
                    self.record_password_reset_delivery_audit(
                        None,
                        "failed",
                        "smtp",
                        None,
                        None,
                        Some("ambiguous account email for password reset"),
                        true,
                    )
                    .await;
                }
                return Err(err);
            }
        };

        let dest_email = issued
            .recipient_email
            .clone()
            .ok_or_else(|| MonarrError::Parse("user has invalid bound email".into()))?;
        let token_str = issued.raw_token.expose_secret();
        let expires_s = issued.expires_at.to_rfc3339();
        let plain_body = format!(
            "A password reset was requested for your Monarr account.\n\
             Reset token: {token_str}\n\
             Reset path: /reset-password/{token_str}\n\
             Expires at: {expires_s}\n\n\
             If you did not request this reset, you can ignore this message."
        );
        let html_body =
            crate::email_template::render_generic_email("Monarr Password Reset", &plain_body).html;

        match crate::email::send_smtp_email_html(
            &email_cfg,
            Some(vec![dest_email]),
            "Monarr Password Reset",
            &plain_body,
            Some(&html_body),
        )
        .await
        {
            Ok(_) => {
                self.record_password_reset_delivery_audit(
                    Some(&issued.user_id),
                    "sent",
                    "smtp",
                    Some(&issued.token_hash),
                    Some(issued.attempt_seq),
                    None,
                    true,
                )
                .await;
                Ok(json!({ "status": "ok" }))
            }
            Err(err) => {
                let mut safe_err = err.to_string().replace(token_str, "[redacted]");
                safe_err = safe_err.chars().take(240).collect();

                match self
                    .auth_service
                    .revoke_password_reset_token_by_digest(&issued.user_id, &issued.token_hash)
                    .await
                {
                    Ok(revoked) => {
                        let status = if revoked {
                            "failed"
                        } else {
                            "superseded_failed"
                        };
                        self.record_password_reset_delivery_audit(
                            Some(&issued.user_id),
                            status,
                            "smtp",
                            Some(&issued.token_hash),
                            Some(issued.attempt_seq),
                            Some(&safe_err),
                            revoked,
                        )
                        .await;
                        tracing::warn!(
                            user_id = %issued.user_id,
                            token_digest = %issued.token_hash,
                            revoked,
                            "password reset email delivery failed: {safe_err}"
                        );
                        Err(err)
                    }
                    Err(revoke_err) => {
                        let safe_revoke: String = revoke_err
                            .to_string()
                            .replace(token_str, "[redacted]")
                            .chars()
                            .take(120)
                            .collect();
                        let combined_detail =
                            format!("delivery failed ({safe_err}); cleanup failed ({safe_revoke})");
                        self.record_password_reset_delivery_audit(
                            Some(&issued.user_id),
                            "held_cleanup_failed",
                            "smtp",
                            Some(&issued.token_hash),
                            Some(issued.attempt_seq),
                            Some(&combined_detail),
                            true,
                        )
                        .await;
                        tracing::error!(
                            user_id = %issued.user_id,
                            token_digest = %issued.token_hash,
                            "password reset delivery AND scoped cleanup failed (held): {combined_detail}"
                        );
                        Err(MonarrError::Database(format!(
                            "password reset delivery failed and token cleanup could not complete: {safe_revoke}"
                        )))
                    }
                }
            }
        }
    }

    pub(super) async fn cp_seerr_confirm_password_reset(
        &self,
        guid: &str,
        new_password: &str,
    ) -> Result<Value> {
        self.gate(ModuleId::Requests)?;
        self.ensure_mutations_allowed("seerr_confirm_password_reset")
            .await?;
        self.auth_service
            .consume_password_reset_token(guid, &SecretString::new(new_password))
            .await?;
        Ok(json!({ "status": "ok" }))
    }

    pub(super) async fn cp_seerr_user_settings_get(
        &self,
        user_id: &str,
        section: &str,
    ) -> Result<Value> {
        self.gate(ModuleId::Requests)?;
        let user = self
            .auth_service
            .get_user_by_id(user_id)
            .await?
            .ok_or_else(|| MonarrError::NotFound(format!("user '{user_id}' not found")))?;
        match section {
            "main" => {
                let main = self.seerr.get_user_main_settings(&user.id).await?;
                Ok(json!({
                    "username": user.username,
                    "email": user.email.unwrap_or_default(),
                    "displayName": user.display_name.unwrap_or_else(|| user.username.clone()),
                    "locale": main.locale,
                    "region": main.region,
                    "originalLanguage": main.original_language,
                    "discoverRegion": main.discover_region,
                    "watchlistSyncMovies": main.watchlist_sync_movies,
                    "watchlistSyncTv": main.watchlist_sync_tv,
                    "movieQuotaLimit": user.movie_quota_limit,
                    "movieQuotaDays": user.movie_quota_days,
                    "tvQuotaLimit": user.tv_quota_limit,
                    "tvQuotaDays": user.tv_quota_days,
                }))
            }
            "permissions" => Ok(json!({
                "permissions": user.permissions.bits(),
            })),
            "password" => Ok(json!({
                "hasPassword": matches!(user.auth_provider.as_str(), "local" | "both"),
            })),
            "notifications" => {
                let mut map = user
                    .notify_prefs_json
                    .as_object()
                    .cloned()
                    .unwrap_or_default();
                map.remove("permissions");
                map.entry("emailEnabled".to_string())
                    .or_insert_with(|| json!(true));
                map.entry("webPushEnabled".to_string())
                    .or_insert_with(|| json!(false));
                map.entry("discordEnabled".to_string())
                    .or_insert_with(|| json!(false));
                map.entry("notificationTypes".to_string())
                    .or_insert_with(|| json!({}));
                Ok(Value::Object(map))
            }
            _ => Err(MonarrError::Parse(format!(
                "unsupported user settings section '{section}'"
            ))),
        }
    }

    pub(super) async fn cp_seerr_user_settings_update(
        &self,
        user_id: &str,
        section: &str,
        mut patch: Value,
        is_privileged: bool,
    ) -> Result<Value> {
        self.gate(ModuleId::Requests)?;
        self.ensure_mutations_allowed("seerr_user_settings_update")
            .await?;
        // The web layer states whether the caller is a full admin. Without that, a caller
        // acting on someone else is a MANAGE_USERS holder: they may not touch an admin
        // account, nor attach or detach anyone's login identity.
        let actor_is_admin = patch
            .as_object_mut()
            .and_then(|obj| obj.remove("__actor_is_admin"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if is_privileged && !actor_is_admin && user_id != "__import__" {
            if section.starts_with("linked_accounts_") {
                return Err(MonarrError::Policy(
                    "forbidden: only the user or an admin may change linked accounts".into(),
                ));
            }
            let target_is_admin = self
                .auth_service
                .get_user_by_id(user_id)
                .await?
                .ok_or_else(|| MonarrError::NotFound(format!("user '{user_id}' not found")))?
                .is_admin();
            if target_is_admin {
                return Err(MonarrError::Policy(
                    "forbidden: only an admin may change an admin account".into(),
                ));
            }
        }
        let Some(obj) = patch.as_object() else {
            return Err(MonarrError::Parse(
                "user settings payload must be a JSON object".into(),
            ));
        };
        match section {
            "main" => {
                if !is_privileged {
                    for forbidden in [
                        "permissions",
                        "role",
                        "is_admin",
                        "isAdmin",
                        "enabled",
                        "movieQuotaLimit",
                        "movie_quota_limit",
                        "movieQuotaDays",
                        "movie_quota_days",
                        "tvQuotaLimit",
                        "tv_quota_limit",
                        "tvQuotaDays",
                        "tv_quota_days",
                        "autoApproveMovies",
                        "autoApproveTv",
                        "autoApprove4k",
                        "allow4kRequests",
                    ] {
                        if obj.contains_key(forbidden) {
                            return Err(MonarrError::Policy(format!(
                                "forbidden: '{forbidden}' requires MANAGE_USERS or admin permission"
                            )));
                        }
                    }
                }
                let mut upd = monarr_arr::ops::seerr::UpdateUserInput::default();
                let mut needs_user_upd = false;
                if let Some(dn) = obj
                    .get("displayName")
                    .or_else(|| obj.get("display_name"))
                    .and_then(Value::as_str)
                {
                    upd.display_name = Some(Some(dn.trim().to_string()));
                    needs_user_upd = true;
                }
                if let Some(em) = obj.get("email").and_then(Value::as_str) {
                    upd.email = Some(Some(em.trim().to_string()));
                    needs_user_upd = true;
                }
                if is_privileged {
                    if let Some(v) = obj
                        .get("movieQuotaLimit")
                        .or_else(|| obj.get("movie_quota_limit"))
                    {
                        upd.movie_quota_limit =
                            Some(v.as_u64().and_then(|n| u32::try_from(n).ok()));
                        needs_user_upd = true;
                    }
                    if let Some(v) = obj
                        .get("movieQuotaDays")
                        .or_else(|| obj.get("movie_quota_days"))
                        .and_then(Value::as_u64)
                        .and_then(|n| u32::try_from(n).ok())
                    {
                        upd.movie_quota_days = Some(v);
                        needs_user_upd = true;
                    }
                    if let Some(v) = obj
                        .get("tvQuotaLimit")
                        .or_else(|| obj.get("tv_quota_limit"))
                    {
                        upd.tv_quota_limit = Some(v.as_u64().and_then(|n| u32::try_from(n).ok()));
                        needs_user_upd = true;
                    }
                    if let Some(v) = obj
                        .get("tvQuotaDays")
                        .or_else(|| obj.get("tv_quota_days"))
                        .and_then(Value::as_u64)
                        .and_then(|n| u32::try_from(n).ok())
                    {
                        upd.tv_quota_days = Some(v);
                        needs_user_upd = true;
                    }
                    if let Some(b) = obj.get("allow4kRequests").and_then(Value::as_bool) {
                        upd.allow_4k_requests = Some(b);
                        needs_user_upd = true;
                    }
                    if let Some(b) = obj.get("autoApproveMovies").and_then(Value::as_bool) {
                        upd.auto_approve_movies = Some(b);
                        needs_user_upd = true;
                    }
                    if let Some(b) = obj.get("autoApproveTv").and_then(Value::as_bool) {
                        upd.auto_approve_tv = Some(b);
                        needs_user_upd = true;
                    }
                    if let Some(b) = obj.get("autoApprove4k").and_then(Value::as_bool) {
                        upd.auto_approve_4k = Some(b);
                        needs_user_upd = true;
                    }
                }
                if needs_user_upd {
                    self.auth_service.update_user(user_id, upd).await?;
                }
                let _ = self
                    .seerr
                    .update_user_main_settings(user_id, &patch)
                    .await?;
                self.cp_seerr_user_settings_get(user_id, "main").await
            }
            "permissions" => {
                if !is_privileged {
                    return Err(MonarrError::Policy(
                        "forbidden: MANAGE_USERS or admin permission required".into(),
                    ));
                }
                let Some(bits) = obj
                    .get("permissions")
                    .and_then(Value::as_u64)
                    .and_then(|n| u32::try_from(n).ok())
                else {
                    return Err(MonarrError::Parse(
                        "numeric 'permissions' bitmask is required".into(),
                    ));
                };
                let flags = monarr_arr::ops::seerr::PermissionFlags::from_bits(bits);
                let upd = monarr_arr::ops::seerr::UpdateUserInput {
                    permissions: Some(flags),
                    allow_4k_requests: Some(
                        flags.contains(monarr_arr::ops::seerr::Permission::Request4k),
                    ),
                    auto_approve_movies: Some(
                        flags.contains(monarr_arr::ops::seerr::Permission::AutoApprove),
                    ),
                    auto_approve_tv: Some(
                        flags.contains(monarr_arr::ops::seerr::Permission::AutoApprove),
                    ),
                    auto_approve_4k: Some(
                        flags.contains(monarr_arr::ops::seerr::Permission::AutoApprove4k),
                    ),
                    ..Default::default()
                };
                let updated = self.auth_service.update_user(user_id, upd).await?;
                Ok(json!({ "permissions": updated.permissions.bits() }))
            }
            "password" => {
                let new_pw = obj
                    .get("newPassword")
                    .or_else(|| obj.get("password"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if new_pw.len() > 1024
                    || new_pw.chars().count() < 8
                    || new_pw.chars().any(char::is_control)
                {
                    return Err(MonarrError::Parse(
                        "newPassword must contain at least 8 printable characters and use at most 1024 bytes".into(),
                    ));
                }
                let current_pw = obj
                    .get("currentPassword")
                    .or_else(|| obj.get("current_password"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if is_privileged {
                    // A reset by an admin or user manager: no current password, and
                    // `update_user` signs the user out everywhere.
                    let upd = monarr_arr::ops::seerr::UpdateUserInput {
                        password: Some(SecretString::new(new_pw.to_string())),
                        ..Default::default()
                    };
                    self.auth_service.update_user(user_id, upd).await?;
                } else {
                    self.auth_service
                        .change_user_password(user_id, current_pw, new_pw)
                        .await?;
                }
                Ok(json!({ "updated": true }))
            }
            "notifications" => {
                for forbidden in ["permissions", "role", "is_admin", "isAdmin", "enabled"] {
                    if obj.contains_key(forbidden) {
                        return Err(MonarrError::Policy(format!(
                            "forbidden: '{forbidden}' cannot be modified via notification settings"
                        )));
                    }
                }
                let mut clean = serde_json::Map::new();
                for (k, v) in obj {
                    if matches!(
                        k.as_str(),
                        "emailEnabled"
                            | "pgpKey"
                            | "discordEnabled"
                            | "discordEnabledTypes"
                            | "discordId"
                            | "pushbulletAccessToken"
                            | "pushoverApplicationToken"
                            | "pushoverUserKey"
                            | "pushoverSound"
                            | "telegramEnabled"
                            | "telegramBotUsername"
                            | "telegramChatId"
                            | "telegramSendSilently"
                            | "webPushEnabled"
                            | "notificationTypes"
                    ) {
                        clean.insert(k.clone(), v.clone());
                    }
                }
                self.auth_service
                    .update_user_notification_prefs(user_id, Value::Object(clean))
                    .await?;
                self.cp_seerr_user_settings_get(user_id, "notifications")
                    .await
            }
            "linked_accounts_plex_link" => {
                self.cp_seerr_link_external_account(
                    user_id,
                    monarr_arr::ops::seerr::ExternalAuthProvider::Plex,
                    &patch,
                )
                .await
            }
            "linked_accounts_jellyfin_link" => {
                self.cp_seerr_link_external_account(
                    user_id,
                    monarr_arr::ops::seerr::ExternalAuthProvider::Jellyfin,
                    &patch,
                )
                .await
            }
            "linked_accounts_plex_unlink" => {
                self.cp_seerr_unlink_external_account(
                    user_id,
                    monarr_arr::ops::seerr::ExternalAuthProvider::Plex,
                    &patch,
                )
                .await
            }
            "linked_accounts_jellyfin_unlink" => {
                self.cp_seerr_unlink_external_account(
                    user_id,
                    monarr_arr::ops::seerr::ExternalAuthProvider::Jellyfin,
                    &patch,
                )
                .await
            }
            "import_from_plex" => {
                if !is_privileged {
                    return Err(MonarrError::Policy(
                        "forbidden: MANAGE_USERS or admin permission required".into(),
                    ));
                }
                self.cp_seerr_import_plex_users(&patch).await
            }
            "import_from_jellyfin" => {
                if !is_privileged {
                    return Err(MonarrError::Policy(
                        "forbidden: MANAGE_USERS or admin permission required".into(),
                    ));
                }
                self.cp_seerr_import_jellyfin_users(&patch).await
            }
            _ => Err(MonarrError::Parse(format!(
                "unsupported user settings section '{section}'"
            ))),
        }
    }

    async fn resolve_configured_jellyfin_auth_target(
        &self,
        requested_host: Option<&str>,
        requested_sid: Option<&str>,
    ) -> Result<(String, Option<String>, bool)> {
        let cfg_val = self.db.get_kv("seerr.settings.jellyfin").await?;
        let mut candidates: Vec<(String, Option<String>, bool)> = Vec::new();
        if let Some(ref val) = cfg_val {
            let push_entry = |entry: &Value, out: &mut Vec<(String, Option<String>, bool)>| {
                if let Some(raw_url) = entry
                    .get("hostname")
                    .or_else(|| entry.get("url"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let sid = entry
                        .get("serverId")
                        .or_else(|| entry.get("server_id"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToOwned::to_owned);
                    let auto_create = entry
                        .get("autoCreate")
                        .or_else(|| entry.get("auto_create"))
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    out.push((raw_url.trim_end_matches('/').to_string(), sid, auto_create));
                }
            };
            if let Some(arr) = val
                .get("servers")
                .and_then(Value::as_array)
                .or_else(|| val.as_array())
            {
                for item in arr {
                    push_entry(item, &mut candidates);
                }
            } else {
                push_entry(val, &mut candidates);
            }
        }

        if !candidates.is_empty() {
            let norm_host = requested_host.map(|h| h.trim().trim_end_matches('/').to_string());
            let matched = candidates.iter().find(|(url, sid, _)| {
                let host_ok = norm_host
                    .as_deref()
                    .is_none_or(|h| url.eq_ignore_ascii_case(h));
                let sid_ok = requested_sid.is_none_or(|req_s| sid.as_deref() == Some(req_s));
                host_ok && sid_ok
            });
            let (raw_url, sid, auto_create) = matched.cloned().ok_or_else(|| {
                MonarrError::Policy("jellyfin server not configured or does not match".into())
            })?;
            if norm_host.is_none() && requested_sid.is_none() && candidates.len() > 1 {
                return Err(MonarrError::Parse(
                    "multiple jellyfin servers configured; specify 'hostname' or 'serverId'".into(),
                ));
            }
            let validated = validate_jellyfin_base_url(&raw_url)?;
            let expected_sid = sid.or_else(|| requested_sid.map(ToOwned::to_owned));
            return Ok((validated, expected_sid, auto_create));
        }

        Err(MonarrError::Config(
            "jellyfin authentication server is not configured".into(),
        ))
    }

    /// The public invite endpoint may carry provider credentials. Identity fields
    /// from the request are consistency checks only, never authoritative bindings.
    pub(in crate::runtime) async fn verify_invite_identity(
        &self,
        req: &Value,
    ) -> Result<Option<monarr_arr::ops::seerr::ExternalIdentityInput>> {
        use monarr_arr::ops::seerr::ExternalAuthProvider;
        let plex = req.get("plex");
        let jellyfin = req.get("jellyfin");
        if plex.is_some() && jellyfin.is_some() {
            return Err(MonarrError::Parse("ambiguous invite provider".into()));
        }
        let credentials = plex.or(jellyfin).unwrap_or(req);
        if !credentials.is_object() {
            return Err(MonarrError::Parse("invalid invite credentials".into()));
        }
        let requested = req
            .get("provider")
            .map(|val| serde_json::from_value::<ExternalAuthProvider>(val.clone()))
            .transpose()
            .map_err(|_| MonarrError::Parse("invalid invite provider".into()))?;
        let inferred = if plex.is_some()
            || req.get("plex_token").is_some()
            || req.get("plex_user_id").is_some()
        {
            Some(ExternalAuthProvider::Plex)
        } else if jellyfin.is_some() || req.get("jellyfin_password").is_some() {
            Some(ExternalAuthProvider::Jellyfin)
        } else {
            None
        };
        if requested.is_some() && inferred.is_some() && requested != inferred {
            return Err(MonarrError::Parse("conflicting invite providers".into()));
        }
        let server_keys = ["server_instance", "serverInstance", "serverId", "machineId"];
        let sid = extract_opt_str(credentials, &server_keys)
            .or_else(|| extract_opt_str(req, &server_keys));
        let verified = match requested.or(inferred) {
            None => {
                if sid.is_some()
                    || [
                        "remote_user_id",
                        "remoteUserId",
                        "plexUserId",
                        "authToken",
                        "scope",
                    ]
                    .iter()
                    .any(|k| req.get(*k).is_some())
                {
                    return Err(MonarrError::Policy(
                        "invite identity requires verified provider credentials".into(),
                    ));
                }
                return Ok(None);
            }
            Some(ExternalAuthProvider::Plex) => {
                let token =
                    extract_opt_str(credentials, &["plex_token", "authToken", "auth_token"])
                        .filter(|s| s.len() <= 2048 && !s.chars().any(char::is_control))
                        .ok_or_else(|| {
                            MonarrError::Parse("Plex authentication token required".into())
                        })?;
                let configured = self
                    .config
                    .read()
                    .await
                    .plex
                    .machine_id
                    .clone()
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| {
                        MonarrError::Config("Plex machine identity is not configured".into())
                    })?;
                if sid.as_deref().is_some_and(|s| s != configured.trim()) {
                    return Err(MonarrError::Policy(
                        "invite server does not match configured Plex server".into(),
                    ));
                }
                let (base, _) = resolve_ext_plex_tv_base_url(req.get("plex_tv_base_url"))?;
                self.verify_plex_token_identity(&base, &token, configured.trim(), None)
                    .await?
            }
            Some(ExternalAuthProvider::Jellyfin) => {
                let username = extract_opt_str(credentials, &["username"])
                    .or_else(|| extract_opt_str(req, &["username"]))
                    .filter(|v| v.len() <= 128 && !v.chars().any(char::is_control))
                    .ok_or_else(|| MonarrError::Parse("Jellyfin username required".into()))?;
                // Keep the remote credential separate from any new local password.
                let password = jellyfin
                    .and_then(|v| v.get("password"))
                    .or_else(|| req.get("jellyfin_password"))
                    .and_then(Value::as_str)
                    .filter(|v| {
                        !v.is_empty() && v.len() <= 1024 && !v.chars().any(char::is_control)
                    })
                    .ok_or_else(|| MonarrError::Parse("Jellyfin password required".into()))?;
                let host = extract_opt_str(credentials, &["hostname", "serverUrl", "server_url"]);
                let (base, expected, _) = self
                    .resolve_configured_jellyfin_auth_target(host.as_deref(), sid.as_deref())
                    .await?;
                self.verify_jellyfin_credentials(&base, &username, password, expected.as_deref())
                    .await?
            }
            Some(ExternalAuthProvider::Emby) => {
                return Err(MonarrError::Policy(
                    "Emby invite verification is unavailable".into(),
                ))
            }
        };
        for claim in [req, credentials] {
            for (keys, verified_id) in [
                (server_keys.as_slice(), &verified.server_instance),
                (
                    [
                        "remote_user_id",
                        "remoteUserId",
                        "plex_user_id",
                        "plexUserId",
                    ]
                    .as_slice(),
                    &verified.remote_user_id,
                ),
            ] {
                for key in keys {
                    if claim
                        .get(*key)
                        .is_some_and(|v| v.as_str().map(str::trim) != Some(verified_id.as_str()))
                    {
                        return Err(MonarrError::Policy(
                            "invite identity does not match verified account".into(),
                        ));
                    }
                }
            }
        }
        Ok(Some(verified))
    }

    async fn verify_plex_token_identity(
        &self,
        tv_base: &str,
        auth_token: &str,
        server_instance: &str,
        expected_uid: Option<&str>,
    ) -> Result<monarr_arr::ops::seerr::ExternalIdentityInput> {
        let client_id = self
            .config
            .read()
            .await
            .plex
            .client_identifier
            .clone()
            .unwrap_or_else(|| "monarr-seerr".to_string());
        let user_url = format!("{tv_base}/api/v2/user");
        let parsed_user_url = monarr_kernel::http::validate_http_url_with_policy(
            &user_url,
            monarr_kernel::IpScopePolicy::AllowPrivateButBlockMetadata,
        )?;
        let resp = self
            .http_pool
            .no_redirect_lan_safe()
            .get(parsed_user_url)
            .header("Accept", "application/json")
            .header("X-Plex-Product", "Monarr")
            .header("X-Plex-Client-Identifier", &client_id)
            .header("X-Plex-Token", auth_token)
            .timeout(std::time::Duration::from_secs(12))
            .send()
            .await
            .map_err(|e| MonarrError::Network(format!("plex.tv /api/v2/user failed: {e}")))?;
        if resp.status().as_u16() == 401 || resp.status().as_u16() == 403 {
            return Err(MonarrError::Policy(
                "invalid plex authentication token".into(),
            ));
        }
        if !resp.status().is_success() {
            return Err(MonarrError::Network(format!(
                "plex.tv user HTTP {}",
                resp.status().as_u16()
            )));
        }
        let val: Value = resp
            .json()
            .await
            .map_err(|e| MonarrError::Parse(format!("plex.tv user JSON error: {e}")))?;
        let remote_user_id = val
            .get("id")
            .and_then(|v| {
                v.as_u64()
                    .map(|n| n.to_string())
                    .or_else(|| v.as_str().map(|s| s.trim().to_string()))
            })
            .or_else(|| {
                val.get("uuid")
                    .and_then(Value::as_str)
                    .map(|s| s.trim().to_string())
            })
            .filter(|s| !s.is_empty())
            .ok_or_else(|| MonarrError::Policy("plex user id missing from verification".into()))?;
        if let Some(exp) = expected_uid {
            if exp != remote_user_id {
                return Err(MonarrError::Policy(
                    "plexUserId does not match authenticated Plex token".into(),
                ));
            }
        }
        let remote_username = val
            .get("username")
            .or_else(|| val.get("title"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&remote_user_id)
            .to_string();
        let email = extract_opt_str(&val, &["email"]);
        let thumb_url = extract_opt_str(&val, &["thumb"]);

        let resources_url = format!("{tv_base}/api/v2/resources?includeHttps=1&includeRelay=1");
        let parsed_res_url = monarr_kernel::http::validate_http_url_with_policy(
            &resources_url,
            monarr_kernel::IpScopePolicy::AllowPrivateButBlockMetadata,
        )?;
        let resources = self
            .http_pool
            .no_redirect_lan_safe()
            .get(parsed_res_url)
            .header("Accept", "application/json")
            .header("X-Plex-Product", "Monarr")
            .header("X-Plex-Client-Identifier", &client_id)
            .header("X-Plex-Token", auth_token)
            .timeout(std::time::Duration::from_secs(12))
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .map_err(|_| MonarrError::Network("Plex membership could not be verified".into()))?
            .json::<Vec<Value>>()
            .await
            .map_err(|_| MonarrError::Parse("invalid Plex membership inventory".into()))?;
        if !resources.iter().any(|r| {
            r.get("clientIdentifier").and_then(Value::as_str) == Some(server_instance)
                && r.get("provides")
                    .and_then(Value::as_str)
                    .is_some_and(|v| v.split(',').any(|s| s.trim() == "server"))
        }) {
            return Err(MonarrError::Policy(
                "plex account lacks membership on configured Plex server".into(),
            ));
        }

        Ok(monarr_arr::ops::seerr::ExternalIdentityInput {
            provider: monarr_arr::ops::seerr::ExternalAuthProvider::Plex,
            server_instance: server_instance.to_string(),
            remote_user_id,
            remote_username: remote_username.clone(),
            email,
            display_name: Some(remote_username),
            thumb_url,
            access_token: Some(SecretString::new(auth_token.to_string())),
        })
    }

    async fn fetch_jellyfin_public_server_id(&self, base_url: &str) -> Result<String> {
        let info_url = format!("{base_url}/System/Info/Public");
        let parsed = monarr_kernel::http::validate_http_url_with_policy(
            &info_url,
            monarr_kernel::IpScopePolicy::AllowPrivateButBlockMetadata,
        )?;
        let resp = self
            .http_pool
            .no_redirect_lan_safe()
            .get(parsed)
            .header("Accept", "application/json")
            .timeout(std::time::Duration::from_secs(10))
            .send()
            .await
            .map_err(|e| {
                MonarrError::Network(format!("jellyfin /System/Info/Public failed: {e}"))
            })?;
        if !resp.status().is_success() {
            return Err(MonarrError::Network(format!(
                "jellyfin /System/Info/Public HTTP {}",
                resp.status().as_u16()
            )));
        }
        let info: Value = resp
            .json()
            .await
            .map_err(|e| MonarrError::Parse(format!("jellyfin System/Info/Public JSON: {e}")))?;
        info.get("Id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty() && s.len() <= 128 && !s.chars().any(char::is_control))
            .map(ToOwned::to_owned)
            .ok_or_else(|| MonarrError::Parse("jellyfin server Id missing".into()))
    }

    async fn verify_jellyfin_credentials(
        &self,
        base_url: &str,
        username: &str,
        password: &str,
        expected_server_id: Option<&str>,
    ) -> Result<monarr_arr::ops::seerr::ExternalIdentityInput> {
        let server_id = self.fetch_jellyfin_public_server_id(base_url).await?;
        if let Some(exp) = expected_server_id {
            if exp != server_id {
                return Err(MonarrError::Policy(
                    "jellyfin serverId does not match target server".into(),
                ));
            }
        }
        const AUTH_PATH: &str = "Users/AuthenticateByName";
        let auth_url = format!("{base_url}/{AUTH_PATH}");
        let parsed = monarr_kernel::http::validate_http_url_with_policy(
            &auth_url,
            monarr_kernel::IpScopePolicy::AllowPrivateButBlockMetadata,
        )?;
        let resp = self
            .http_pool
            .no_redirect_lan_safe()
            .post(parsed)
            .header("Accept", "application/json")
            .header(
                "Authorization",
                "MediaBrowser Client=\"Monarr\", Device=\"Monarr\", DeviceId=\"monarr-seerr\", Version=\"1.0.0\"",
            )
            .json(&json!({ "Username": username, "Pw": password }))
            .timeout(std::time::Duration::from_secs(12))
            .send()
            .await
            .map_err(|e| {
                MonarrError::Network(format!("jellyfin /{AUTH_PATH} failed: {e}"))
            })?;
        if resp.status().as_u16() == 401 || resp.status().as_u16() == 403 {
            return Err(MonarrError::Policy("invalid jellyfin credentials".into()));
        }
        if !resp.status().is_success() {
            return Err(MonarrError::Network(format!(
                "jellyfin authenticate HTTP {}",
                resp.status().as_u16()
            )));
        }
        let body: Value = resp
            .json()
            .await
            .map_err(|e| MonarrError::Parse(format!("jellyfin authenticate JSON error: {e}")))?;
        let access_token = body
            .get("AccessToken")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| MonarrError::Policy("jellyfin AccessToken missing".into()))?;
        let user_obj = body
            .get("User")
            .and_then(Value::as_object)
            .ok_or_else(|| MonarrError::Policy("jellyfin User payload missing".into()))?;
        if user_obj
            .get("Policy")
            .and_then(|p| p.get("IsDisabled"))
            .and_then(Value::as_bool)
            == Some(true)
        {
            return Err(MonarrError::Policy("jellyfin account is disabled".into()));
        }
        if let Some(resp_sid) = user_obj
            .get("ServerId")
            .or_else(|| body.get("ServerId"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if resp_sid != server_id {
                return Err(MonarrError::Policy(
                    "jellyfin ServerId mismatch between public info and session".into(),
                ));
            }
        }
        let remote_user_id = user_obj
            .get("Id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty() && s.len() <= 128 && !s.chars().any(char::is_control))
            .ok_or_else(|| MonarrError::Policy("jellyfin immutable User.Id missing".into()))?
            .to_string();
        let remote_username = user_obj
            .get("Name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(username)
            .to_string();
        Ok(monarr_arr::ops::seerr::ExternalIdentityInput {
            provider: monarr_arr::ops::seerr::ExternalAuthProvider::Jellyfin,
            server_instance: server_id,
            remote_user_id,
            remote_username: remote_username.clone(),
            email: None,
            display_name: Some(remote_username),
            thumb_url: None,
            access_token: Some(SecretString::new(access_token.to_string())),
        })
    }

    pub(crate) async fn cp_seerr_link_external_account(
        &self,
        user_id: &str,
        provider: monarr_arr::ops::seerr::ExternalAuthProvider,
        patch: &Value,
    ) -> Result<Value> {
        let user = self
            .auth_service
            .get_user_by_id(user_id)
            .await?
            .ok_or_else(|| MonarrError::NotFound(format!("user '{user_id}' not found")))?;
        if !user.enabled {
            return Err(MonarrError::Policy("user account is disabled".into()));
        }

        let input = match provider {
            monarr_arr::ops::seerr::ExternalAuthProvider::Plex => {
                let auth_token = extract_opt_str(patch, &["authToken", "auth_token"])
                    .filter(|s| s.len() <= 2048 && !s.chars().any(char::is_control))
                    .ok_or_else(|| MonarrError::Parse("valid 'authToken' is required".into()))?;
                let (tv_base, _) = resolve_ext_plex_tv_base_url(patch.get("plex_tv_base_url"))?;
                let configured_mid = self
                    .config
                    .read()
                    .await
                    .plex
                    .machine_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned);
                let requested_sid = extract_opt_str(
                    patch,
                    &["serverId", "serverInstance", "server_instance", "machineId"],
                );
                let configured_mid = configured_mid.ok_or_else(|| {
                    MonarrError::Policy(
                        "Plex account linking requires a configured Plex server (plex.machine_id)"
                            .into(),
                    )
                })?;
                if let Some(ref req_sid) = requested_sid {
                    if req_sid != &configured_mid {
                        return Err(MonarrError::Policy(
                            "requested serverId does not match configured Plex server".into(),
                        ));
                    }
                }
                let server_instance = configured_mid;
                let expected_uid = extract_opt_str(patch, &["plexUserId", "plex_user_id"]);
                self.verify_plex_token_identity(
                    &tv_base,
                    &auth_token,
                    &server_instance,
                    expected_uid.as_deref(),
                )
                .await?
            }
            monarr_arr::ops::seerr::ExternalAuthProvider::Jellyfin => {
                let username = extract_opt_str(patch, &["username"])
                    .filter(|s| s.len() <= 128 && !s.chars().any(char::is_control))
                    .ok_or_else(|| MonarrError::Parse("valid 'username' is required".into()))?;
                let password = patch
                    .get("password")
                    .and_then(Value::as_str)
                    .filter(|s| {
                        !s.is_empty() && s.len() <= 1024 && !s.chars().any(char::is_control)
                    })
                    .ok_or_else(|| MonarrError::Parse("valid 'password' is required".into()))?;
                let requested_host =
                    extract_opt_str(patch, &["hostname", "serverUrl", "server_url"]);
                let requested_sid =
                    extract_opt_str(patch, &["serverId", "serverInstance", "server_instance"]);
                let (base_url, expected_sid, _) = self
                    .resolve_configured_jellyfin_auth_target(
                        requested_host.as_deref(),
                        requested_sid.as_deref(),
                    )
                    .await?;
                self.verify_jellyfin_credentials(
                    &base_url,
                    &username,
                    password,
                    expected_sid.as_deref().or(requested_sid.as_deref()),
                )
                .await?
            }
            monarr_arr::ops::seerr::ExternalAuthProvider::Emby => {
                return Err(MonarrError::Parse("unsupported provider".into()));
            }
        };

        let (_, binding) = self
            .auth_service
            .link_external_identity(&user.id, input)
            .await?;
        Ok(json!({
            "linked": true,
            "provider": provider.as_str(),
            "serverId": binding.server_instance,
            "remoteUserId": binding.remote_user_id,
            "remoteUsername": binding.remote_username,
        }))
    }

    async fn cp_seerr_unlink_external_account(
        &self,
        user_id: &str,
        provider: monarr_arr::ops::seerr::ExternalAuthProvider,
        patch: &Value,
    ) -> Result<Value> {
        let _ = self
            .auth_service
            .get_user_by_id(user_id)
            .await?
            .ok_or_else(|| MonarrError::NotFound(format!("user '{user_id}' not found")))?;
        let bindings: Vec<_> = self
            .auth_service
            .list_user_external_identities(user_id)
            .await?
            .into_iter()
            .filter(|b| b.provider == provider)
            .collect();
        if bindings.is_empty() {
            return Err(MonarrError::NotFound(format!(
                "no linked {} account found for user",
                provider.as_str()
            )));
        }
        let req_sid = extract_opt_str(patch, &["serverId", "serverInstance", "server_instance"]);
        let req_uid = extract_opt_str(patch, &["remoteUserId", "remote_user_id", "externalUserId"]);
        let matching: Vec<_> = bindings
            .into_iter()
            .filter(|b| {
                req_sid.as_deref().is_none_or(|s| b.server_instance == s)
                    && req_uid.as_deref().is_none_or(|u| b.remote_user_id == u)
            })
            .collect();
        if matching.is_empty() {
            return Err(MonarrError::NotFound(format!(
                "matching linked {} account not found for user",
                provider.as_str()
            )));
        }
        if matching.len() > 1 {
            return Err(MonarrError::Policy(
                "multiple linked accounts exist; specify 'serverId' and 'remoteUserId'".into(),
            ));
        }
        let target = &matching[0];
        let unlinked = self
            .auth_service
            .unlink_external_identity(
                user_id,
                provider,
                &target.server_instance,
                &target.remote_user_id,
            )
            .await?;
        Ok(json!({
            "unlinked": unlinked,
            "provider": provider.as_str(),
            "serverId": target.server_instance,
            "remoteUserId": target.remote_user_id,
        }))
    }

    async fn cp_seerr_import_plex_users(&self, patch: &Value) -> Result<Value> {
        let (tv_base, _) = resolve_ext_plex_tv_base_url(patch.get("plex_tv_base_url"))?;
        let token = match extract_opt_str(patch, &["plex_token", "authToken", "auth_token"]) {
            Some(t) => SecretString::new(t),
            None => {
                let cfg_tok = self.config.read().await.plex.token.clone();
                match cfg_tok.filter(|t| !t.expose_secret().trim().is_empty()) {
                    Some(t) => t,
                    None => self
                        .open_vault_secret_opt("plex.token")
                        .await?
                        .ok_or_else(|| {
                            MonarrError::Config("Plex admin token not configured".into())
                        })?,
                }
            }
        };
        let configured_mid = self
            .config
            .read()
            .await
            .plex
            .machine_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let server_instance = extract_opt_str(
            patch,
            &["serverId", "serverInstance", "server_instance", "machineId"],
        )
        .or(configured_mid)
        .ok_or_else(|| {
            MonarrError::Config(
                "Plex server identifier ('serverId' or plex.machine_id) is required".into(),
            )
        })?;
        let client_id = self
            .config
            .read()
            .await
            .plex
            .client_identifier
            .clone()
            .unwrap_or_else(|| "monarr-seerr".to_string());
        let friends_url = format!("{tv_base}/api/v2/friends");
        let parsed = monarr_kernel::http::validate_http_url_with_policy(
            &friends_url,
            monarr_kernel::IpScopePolicy::AllowPrivateButBlockMetadata,
        )?;
        let resp = self
            .http_pool
            .no_redirect_lan_safe()
            .get(parsed)
            .header("Accept", "application/json")
            .header("X-Plex-Product", "Monarr")
            .header("X-Plex-Client-Identifier", &client_id)
            .header("X-Plex-Token", token.expose_secret())
            .timeout(std::time::Duration::from_secs(12))
            .send()
            .await
            .map_err(|e| MonarrError::Network(format!("plex.tv /api/v2/friends failed: {e}")))?;
        if !resp.status().is_success() {
            return Err(MonarrError::Network(format!(
                "plex.tv friends HTTP {}",
                resp.status().as_u16()
            )));
        }
        let val: Value = resp
            .json()
            .await
            .map_err(|e| MonarrError::Parse(format!("plex.tv friends JSON error: {e}")))?;
        let friends_arr = val
            .as_array()
            .cloned()
            .or_else(|| val.get("friends").and_then(Value::as_array).cloned())
            .unwrap_or_default();
        let wanted_ids: Option<std::collections::HashSet<String>> = patch
            .get("plexIds")
            .and_then(Value::as_array)
            .filter(|a| !a.is_empty())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| {
                        v.as_u64()
                            .map(|n| n.to_string())
                            .or_else(|| v.as_str().map(|s| s.trim().to_string()))
                    })
                    .filter(|s| !s.is_empty())
                    .collect()
            });

        let mut imported = Vec::new();
        let mut skipped = 0usize;
        for f in friends_arr {
            let Some(pid) = f
                .get("id")
                .and_then(|v| {
                    v.as_u64()
                        .map(|n| n.to_string())
                        .or_else(|| v.as_str().map(|s| s.trim().to_string()))
                })
                .or_else(|| {
                    f.get("uuid")
                        .and_then(Value::as_str)
                        .map(|s| s.trim().to_string())
                })
                .filter(|s| !s.is_empty())
            else {
                skipped += 1;
                continue;
            };
            if wanted_ids.as_ref().is_some_and(|w| !w.contains(&pid)) {
                continue;
            }
            let Some(uname) = f
                .get("username")
                .or_else(|| f.get("title"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                skipped += 1;
                continue;
            };
            if self
                .auth_service
                .get_user_by_external_identity(
                    monarr_arr::ops::seerr::ExternalAuthProvider::Plex,
                    &server_instance,
                    &pid,
                )
                .await?
                .is_some()
                || self
                    .auth_service
                    .get_user_by_username(uname)
                    .await?
                    .is_some()
            {
                skipped += 1;
                continue;
            }
            let email = extract_opt_str(&f, &["email"]);
            let thumb = extract_opt_str(&f, &["thumb"]);
            let created = self
                .auth_service
                .create_user(monarr_arr::ops::seerr::CreateUserInput {
                    username: uname.to_string(),
                    email: email.clone(),
                    display_name: Some(uname.to_string()),
                    password: None,
                    role: monarr_arr::ops::seerr::UserRole::Requester,
                    permissions: None,
                    movie_quota_limit: None,
                    movie_quota_days: None,
                    tv_quota_limit: None,
                    tv_quota_days: None,
                    auto_approve_movies: false,
                    auto_approve_tv: false,
                    auto_approve_4k: false,
                    allow_4k_requests: false,
                    enabled: true,
                })
                .await;
            let Ok(user) = created else {
                skipped += 1;
                continue;
            };
            if let Ok((linked, _)) = self
                .auth_service
                .link_external_identity(
                    &user.id,
                    monarr_arr::ops::seerr::ExternalIdentityInput {
                        provider: monarr_arr::ops::seerr::ExternalAuthProvider::Plex,
                        server_instance: server_instance.clone(),
                        remote_user_id: pid,
                        remote_username: uname.to_string(),
                        email,
                        display_name: Some(uname.to_string()),
                        thumb_url: thumb,
                        access_token: None,
                    },
                )
                .await
            {
                if let Ok(v) = serde_json::to_value(linked) {
                    imported.push(v);
                }
            } else {
                let _ = self.auth_service.delete_user(&user.id).await;
                skipped += 1;
            }
        }
        Ok(json!({ "imported": imported.len(), "skipped": skipped, "users": imported }))
    }

    async fn cp_seerr_import_jellyfin_users(&self, patch: &Value) -> Result<Value> {
        let requested_host = extract_opt_str(patch, &["hostname", "serverUrl", "server_url"]);
        let requested_sid =
            extract_opt_str(patch, &["serverId", "serverInstance", "server_instance"]);
        let cfg_val = self.db.get_kv("seerr.settings.jellyfin").await?;
        let base_url = match requested_host {
            Some(h) => validate_jellyfin_base_url(&h)?,
            None => {
                self.resolve_configured_jellyfin_auth_target(None, requested_sid.as_deref())
                    .await?
                    .0
            }
        };
        let api_key =
            match extract_opt_str(patch, &["apiKey", "api_key", "authToken", "auth_token"]) {
                Some(k) => SecretString::new(k),
                None => {
                    let cfg_k = cfg_val.as_ref().and_then(|v| {
                        v.get("apiKey")
                            .or_else(|| v.get("api_key"))
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(|s| SecretString::new(s.to_string()))
                    });
                    match cfg_k {
                        Some(k) => k,
                        None => self
                            .open_vault_secret_opt("jellyfin.api_key")
                            .await?
                            .ok_or_else(|| {
                                MonarrError::Config("Jellyfin admin apiKey not configured".into())
                            })?,
                    }
                }
            };
        let server_id = self.fetch_jellyfin_public_server_id(&base_url).await?;
        if let Some(exp) = requested_sid.as_deref() {
            if exp != server_id {
                return Err(MonarrError::Policy(
                    "jellyfin serverId does not match target server".into(),
                ));
            }
        }
        let users_url = format!("{base_url}/Users");
        let parsed = monarr_kernel::http::validate_http_url_with_policy(
            &users_url,
            monarr_kernel::IpScopePolicy::AllowPrivateButBlockMetadata,
        )?;
        let resp = self
            .http_pool
            .no_redirect_lan_safe()
            .get(parsed)
            .header("Accept", "application/json")
            .header(
                "Authorization",
                format!(
                    "MediaBrowser Client=\"Monarr\", Device=\"Monarr\", DeviceId=\"monarr-seerr\", Version=\"1.0.0\", Token=\"{}\"",
                    api_key.expose_secret()
                ),
            )
            .timeout(std::time::Duration::from_secs(12))
            .send()
            .await
            .map_err(|e| MonarrError::Network(format!("jellyfin /Users failed: {e}")))?;
        if !resp.status().is_success() {
            return Err(MonarrError::Network(format!(
                "jellyfin /Users HTTP {}",
                resp.status().as_u16()
            )));
        }
        let arr: Vec<Value> = resp
            .json()
            .await
            .map_err(|e| MonarrError::Parse(format!("jellyfin /Users JSON error: {e}")))?;
        let wanted_ids: Option<std::collections::HashSet<String>> = patch
            .get("jellyfinUserIds")
            .and_then(Value::as_array)
            .filter(|a| !a.is_empty())
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
                    .collect()
            });

        let mut imported = Vec::new();
        let mut skipped = 0usize;
        for u in arr {
            let Some(jf_uid) = extract_opt_str(&u, &["Id", "id"]) else {
                skipped += 1;
                continue;
            };
            if wanted_ids.as_ref().is_some_and(|w| !w.contains(&jf_uid)) {
                continue;
            }
            if u.get("Policy")
                .and_then(|p| p.get("IsDisabled"))
                .and_then(Value::as_bool)
                == Some(true)
            {
                skipped += 1;
                continue;
            }
            let Some(uname) = extract_opt_str(&u, &["Name", "name"]) else {
                skipped += 1;
                continue;
            };
            if self
                .auth_service
                .get_user_by_external_identity(
                    monarr_arr::ops::seerr::ExternalAuthProvider::Jellyfin,
                    &server_id,
                    &jf_uid,
                )
                .await?
                .is_some()
                || self
                    .auth_service
                    .get_user_by_username(&uname)
                    .await?
                    .is_some()
            {
                skipped += 1;
                continue;
            }
            // Fail closed: remote Jellyfin users always import as Requester (never auto-Admin).
            let created = self
                .auth_service
                .create_user(monarr_arr::ops::seerr::CreateUserInput {
                    username: uname.clone(),
                    email: None,
                    display_name: Some(uname.clone()),
                    password: None,
                    role: monarr_arr::ops::seerr::UserRole::Requester,
                    permissions: None,
                    movie_quota_limit: None,
                    movie_quota_days: None,
                    tv_quota_limit: None,
                    tv_quota_days: None,
                    auto_approve_movies: false,
                    auto_approve_tv: false,
                    auto_approve_4k: false,
                    allow_4k_requests: false,
                    enabled: true,
                })
                .await;
            let Ok(user) = created else {
                skipped += 1;
                continue;
            };
            if let Ok((linked, _)) = self
                .auth_service
                .link_external_identity(
                    &user.id,
                    monarr_arr::ops::seerr::ExternalIdentityInput {
                        provider: monarr_arr::ops::seerr::ExternalAuthProvider::Jellyfin,
                        server_instance: server_id.clone(),
                        remote_user_id: jf_uid,
                        remote_username: uname.clone(),
                        email: None,
                        display_name: Some(uname),
                        thumb_url: None,
                        access_token: None,
                    },
                )
                .await
            {
                if let Ok(v) = serde_json::to_value(linked) {
                    imported.push(v);
                }
            } else {
                let _ = self.auth_service.delete_user(&user.id).await;
                skipped += 1;
            }
        }
        Ok(json!({ "imported": imported.len(), "skipped": skipped, "users": imported }))
    }

    pub(super) async fn cp_seerr_watchlist_list(&self, user_id: &str) -> Result<Value> {
        self.gate(ModuleId::Requests)?;
        let items = self.seerr.list_user_watchlist(user_id).await?;
        serde_json::to_value(items).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    pub(super) async fn cp_seerr_watchlist_add(&self, user_id: &str, item: Value) -> Result<Value> {
        self.gate(ModuleId::Requests)?;
        self.ensure_mutations_allowed("seerr_watchlist_add").await?;
        let tmdb_id = item
            .get("tmdbId")
            .or_else(|| item.get("tmdb_id"))
            .and_then(Value::as_u64)
            .filter(|&id| id > 0)
            .ok_or_else(|| MonarrError::Parse("positive integer 'tmdbId' is required".into()))?;
        let kind = request_title_kind(&item)?;
        let title = item
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| format!("tmdb:{tmdb_id}"));
        let rating_key = item
            .get("ratingKey")
            .or_else(|| item.get("rating_key"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);

        // Per-title opt-out can restrict, but never bypass, the user's sync settings.
        let allow_request = match item.get("auto_request").or_else(|| item.get("autoRequest")) {
            Some(v) => v
                .as_bool()
                .ok_or_else(|| MonarrError::Parse("auto_request must be a boolean".into()))?,
            None => true,
        };
        let entry = self
            .seerr
            .add_user_watchlist_item(
                user_id,
                monarr_arr::ops::seerr::UserWatchlistInput {
                    tmdb_id,
                    kind,
                    title,
                    rating_key,
                },
            )
            .await?;

        // Downstream native effect: auto-submit request if user watchlist sync is enabled.
        if let Ok(Some(user)) = self.auth_service.get_user_by_id(user_id).await {
            if let Ok(main) = self.seerr.get_user_main_settings(user_id).await {
                let sync_enabled = match kind {
                    MediaKind::Movie => main.watchlist_sync_movies,
                    MediaKind::Tv => main.watchlist_sync_tv,
                    _ => false,
                };
                if allow_request && sync_enabled {
                    let _ = self
                        .seerr
                        .submit_seerr_watchlist_auto_request(&user, &entry)
                        .await;
                }
            }
        }

        serde_json::to_value(entry).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    pub(super) async fn cp_seerr_watchlist_remove(
        &self,
        user_id: &str,
        tmdb_id: u64,
        kind: Option<MediaKind>,
    ) -> Result<bool> {
        self.gate(ModuleId::Requests)?;
        self.ensure_mutations_allowed("seerr_watchlist_remove")
            .await?;
        self.seerr
            .remove_user_watchlist_item(user_id, tmdb_id, kind)
            .await
    }

    pub(super) async fn cp_seerr_override_rules_list(&self) -> Result<Value> {
        self.gate(ModuleId::Requests)?;
        let rules = self.seerr.list_override_rules().await?;
        serde_json::to_value(rules).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    pub(super) async fn cp_seerr_override_rule_create(&self, rule: Value) -> Result<Value> {
        self.gate(ModuleId::Requests)?;
        self.ensure_mutations_allowed("seerr_override_rule_create")
            .await?;
        let input: monarr_arr::ops::seerr::OverrideRuleInput = serde_json::from_value(rule)
            .map_err(|e| MonarrError::Parse(format!("invalid override rule payload: {e}")))?;
        let created = self.seerr.create_override_rule(input).await?;
        serde_json::to_value(created).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    pub(super) async fn cp_seerr_override_rule_update(
        &self,
        rule_id: u64,
        rule: Value,
    ) -> Result<Value> {
        self.gate(ModuleId::Requests)?;
        self.ensure_mutations_allowed("seerr_override_rule_update")
            .await?;
        let input: monarr_arr::ops::seerr::OverrideRuleInput = serde_json::from_value(rule)
            .map_err(|e| MonarrError::Parse(format!("invalid override rule payload: {e}")))?;
        let updated = self.seerr.update_override_rule(rule_id, input).await?;
        serde_json::to_value(updated).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    pub(super) async fn cp_seerr_override_rule_delete(&self, rule_id: u64) -> Result<bool> {
        self.gate(ModuleId::Requests)?;
        self.ensure_mutations_allowed("seerr_override_rule_delete")
            .await?;
        self.seerr.delete_override_rule(rule_id).await
    }

    pub(super) async fn cp_seerr_blocklist_list(&self) -> Result<Value> {
        self.gate(ModuleId::Requests)?;
        let items = self.seerr.list_blocklist().await?;
        serde_json::to_value(items).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    pub(super) async fn cp_seerr_blocklist_add(&self, entry: Value) -> Result<Value> {
        self.gate(ModuleId::Requests)?;
        self.ensure_mutations_allowed("seerr_blocklist_add").await?;
        let tmdb_id = entry
            .get("tmdbId")
            .or_else(|| entry.get("tmdb_id"))
            .and_then(Value::as_u64)
            .filter(|&id| id > 0)
            .ok_or_else(|| MonarrError::Parse("positive integer 'tmdbId' is required".into()))?;
        let kind = request_title_kind(&entry)?;
        let title = entry
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let user_id = entry
            .get("userId")
            .or_else(|| entry.get("user_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let created = self
            .seerr
            .add_blocklist_entry(monarr_arr::ops::seerr::SeerrBlocklistInput {
                reason: entry
                    .get("reason")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                tmdb_id,
                kind,
                title,
                user_id,
            })
            .await?;
        serde_json::to_value(created).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    pub(super) async fn cp_seerr_blocklist_remove(
        &self,
        tmdb_id: u64,
        kind: Option<MediaKind>,
    ) -> Result<bool> {
        self.gate(ModuleId::Requests)?;
        self.ensure_mutations_allowed("seerr_blocklist_remove")
            .await?;
        self.seerr.remove_blocklist_entry(tmdb_id, kind).await
    }

    pub(super) async fn cp_seerr_media_list(&self) -> Result<Value> {
        self.gate(ModuleId::Requests)?;
        let items = self.db.list_catalog_items(None).await?;
        let state = self.seerr.get_seerr_media_state().await?;
        let blocklist = self.seerr.list_blocklist().await?;

        let mut projected: Vec<Value> = items
            .into_iter()
            .filter(|item| {
                matches!(item.kind, MediaKind::Movie | MediaKind::Tv)
                    && !state.deleted_ids.iter().any(|d| d == &item.id)
            })
            .map(|item| {
                let tmdb_id = extract_tmdb_id_from_external(item.external_id.as_deref())
                    .or_else(|| item.metadata_json.get("tmdb_id").and_then(Value::as_u64));
                let tmdb_key = tmdb_id.map(|tid| format!("{}:{tid}", item.kind.as_str()));
                let is_blocklisted = tmdb_id.is_some_and(|tid| {
                    blocklist.iter().any(|b| {
                        b.tmdb_id == tid && b.media_type.eq_ignore_ascii_case(item.kind.as_str())
                    })
                });
                let status_code = state
                    .status_overrides
                    .get(&item.id)
                    .copied()
                    .or_else(|| {
                        tmdb_key
                            .as_deref()
                            .and_then(|k| state.tmdb_status_overrides.get(k).copied())
                    })
                    .unwrap_or_else(|| seerr_media_status_from_catalog(&item.status));
                json!({
                    "id": item.id,
                    "mediaType": item.kind.as_str(),
                    "tmdbId": tmdb_id,
                    "title": item.title,
                    "status": status_code,
                    "blocklisted": is_blocklisted,
                    "createdAt": item.created_at.to_rfc3339(),
                    "updatedAt": item.updated_at.to_rfc3339(),
                })
            })
            .collect();
        projected.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
        Ok(Value::Array(projected))
    }

    pub(super) async fn cp_seerr_media_set_status(
        &self,
        media_id: &str,
        status: &str,
    ) -> Result<Value> {
        self.gate(ModuleId::Requests)?;
        self.ensure_mutations_allowed("seerr_media_set_status")
            .await?;
        let items = self.db.list_catalog_items(None).await?;
        let item = items
            .into_iter()
            .find(|i| i.id == media_id && matches!(i.kind, MediaKind::Movie | MediaKind::Tv))
            .ok_or_else(|| MonarrError::NotFound(format!("media item '{media_id}' not found")))?;
        let tmdb_id = extract_tmdb_id_from_external(item.external_id.as_deref())
            .or_else(|| item.metadata_json.get("tmdb_id").and_then(Value::as_u64));
        let status_code = self
            .seerr
            .set_seerr_media_status(&item.id, Some(item.kind), tmdb_id, status)
            .await?;
        Ok(json!({
            "id": item.id,
            "mediaType": item.kind.as_str(),
            "tmdbId": tmdb_id,
            "status": status_code,
            "updatedAt": Utc::now().to_rfc3339(),
        }))
    }

    pub(super) async fn cp_seerr_media_delete(&self, media_id: &str) -> Result<bool> {
        self.gate(ModuleId::Requests)?;
        self.ensure_mutations_allowed("seerr_media_delete").await?;
        let items = self.db.list_catalog_items(None).await?;
        let Some(item) = items
            .into_iter()
            .find(|i| i.id == media_id && matches!(i.kind, MediaKind::Movie | MediaKind::Tv))
        else {
            return Ok(false);
        };
        let tmdb_id = extract_tmdb_id_from_external(item.external_id.as_deref())
            .or_else(|| item.metadata_json.get("tmdb_id").and_then(Value::as_u64));
        self.seerr
            .delete_seerr_media(&item.id, Some(item.kind), tmdb_id)
            .await
    }

    pub(super) async fn cp_detach_catalog_item_files(
        &self,
        media_id: &str,
        is_4k: Option<bool>,
    ) -> Result<Value> {
        self.cp_detach_files_checked(media_id, is_4k, None).await
    }

    pub(super) async fn cp_detach_files_checked(
        &self,
        media_id: &str,
        is_4k: Option<bool>,
        expected_file_ids: Option<Vec<String>>,
    ) -> Result<Value> {
        let _mutation_guard = self.try_acquire_transition_read_gate("detach_catalog_item_files")?;
        self.gate(ModuleId::Requests)?;
        let target = media_id.trim();
        if target.is_empty() || target.len() > 128 || target.chars().any(char::is_control) {
            return Err(MonarrError::Parse(
                "media_id must be 1..=128 printable characters".into(),
            ));
        }

        // Fail closed on any catalog DB read error — never swallow with `.ok()`.
        let items = self.db.list_catalog_items(None).await?;
        let item = if let Some(exact) = items.iter().find(|i| i.id == target) {
            if exact.kind.is_restricted() {
                return Err(MonarrError::Policy("catalog scope unavailable".into()));
            }
            if !matches!(exact.kind, MediaKind::Movie | MediaKind::Tv) {
                return Err(MonarrError::Policy(
                    "catalog file detach is only supported for movie and tv items".into(),
                ));
            }
            exact.clone()
        } else if expected_file_ids.is_none() && target.bytes().all(|b| b.is_ascii_digit()) {
            let tid = target
                .parse::<u64>()
                .ok()
                .filter(|&n| n > 0)
                .ok_or_else(|| MonarrError::NotFound(format!("media item '{target}' not found")))?;
            let mut matches: Vec<CatalogItem> = items
                .into_iter()
                .filter(|i| {
                    !i.kind.is_restricted()
                        && matches!(i.kind, MediaKind::Movie | MediaKind::Tv)
                        && extract_tmdb_id_from_external(i.external_id.as_deref())
                            .or_else(|| i.metadata_json.get("tmdb_id").and_then(Value::as_u64))
                            == Some(tid)
                })
                .collect();
            match matches.len() {
                0 => {
                    return Err(MonarrError::NotFound(format!(
                        "media item '{target}' not found"
                    )));
                }
                1 => matches.remove(0),
                _ => {
                    return Err(MonarrError::Policy(
                        "ambiguous media target; specify unique catalog item id".into(),
                    ));
                }
            }
        } else {
            // Check whether a restricted row owns this exact id (hidden from list_catalog_items).
            let target_owned = target.to_string();
            let restricted_hit: bool = self
                .db
                .with_conn(move |conn| {
                    conn.query_row(
                        "SELECT EXISTS(SELECT 1 FROM catalog_items WHERE id = ?1 AND monarr_restricted_kind(kind))",
                        params![target_owned],
                        |r| r.get(0),
                    )
                    .map_err(db_err)
                })
                .await?;
            if restricted_hit {
                return Err(MonarrError::Policy("catalog scope unavailable".into()));
            }
            return Err(MonarrError::NotFound(format!(
                "media item '{target}' not found"
            )));
        };

        // Gate target media module, identity hold, runtime mutation lock, and delete policy.
        match item.kind {
            MediaKind::Movie => self.gate(ModuleId::MediaMovies)?,
            MediaKind::Tv => self.gate(ModuleId::MediaTv)?,
            _ => {
                return Err(MonarrError::Policy(
                    "catalog file detach is only supported for movie and tv items".into(),
                ));
            }
        }
        if monarr_core::movie_owner::current()?.is_some_and(|o| o.item_id == item.id) {
            return Err(monarr_core::movie_owner::denied());
        }
        if self.db.catalog_item_has_identity_hold(&item.id).await? {
            return Err(MonarrError::Policy(
                "catalog file identity changed, reconcile held files before removal".into(),
            ));
        }
        self.ensure_item_mutations_allowed(&item.id, "detach_catalog_item_files")
            .await?;
        let cfg_policy = self.config.read().await.general.mutation_policy();
        if !cfg_policy.allows_destructive_delete(item.kind, false) {
            return Err(MonarrError::Policy(
                "destructive delete is not permitted for this catalog kind".into(),
            ));
        }
        #[cfg(feature = "media-library")]
        if !self
            .media
            .mutation_policy()
            .allows_destructive_delete(item.kind, false)
        {
            return Err(MonarrError::Policy(
                "destructive delete is not permitted by media mutation policy".into(),
            ));
        }

        let item_id = item.id.clone();
        let item_kind = item.kind;
        let now = Utc::now();
        let now_s = now.to_rfc3339();

        let (detached_files, remaining_files): (Vec<(String, String)>, usize) = self
            .db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(db_err)?;

                // Re-verify catalog item existence & non-restricted kind inside the write TX.
                let item_row: Option<(String, i64)> = tx
                    .query_row(
                        "SELECT kind, monitored FROM catalog_items
                         WHERE id = ?1 AND NOT monarr_restricted_kind(kind)",
                        params![item_id],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()
                    .map_err(db_err)?;
                let Some((_kind_s, item_monitored)) = item_row else {
                    return Err(MonarrError::NotFound(format!(
                        "media item '{item_id}' not found"
                    )));
                };

                // Identity hold (`superseded = 2`) fails closed inside the TX.
                let has_hold: bool = tx
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM media_files WHERE catalog_item_id = ?1 AND superseded = 2)",
                        params![item_id],
                        |r| r.get(0),
                    )
                    .map_err(db_err)?;
                if has_hold {
                    return Err(MonarrError::Policy(
                        "catalog file identity changed, reconcile held files before removal".into(),
                    ));
                }

                // Read real string `media_files.id` rows scoped strictly to `catalog_item_id`.
                let mut stmt = tx
                    .prepare(
                        "SELECT f.id, f.path, f.quality_label, COALESCE(d.node_ids_json, '[]')
                         FROM media_files f
                         LEFT JOIN media_file_details d ON d.media_file_id = f.id
                         WHERE f.catalog_item_id = ?1 AND f.superseded IN (0, 1)
                         ORDER BY f.imported_at ASC, f.id ASC",
                    )
                    .map_err(db_err)?;
                let file_rows: Vec<(String, String, String, String)> = stmt
                    .query_map(params![item_id], |r| {
                        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
                    })
                    .map_err(db_err)?
                    .collect::<std::result::Result<Vec<_>, _>>()
                    .map_err(db_err)?;
                drop(stmt);

                let is_4k_label = |label: &str| -> bool {
                    let lower = label.to_ascii_lowercase();
                    lower.contains("2160p") || lower.contains("4k") || lower.contains("uhd")
                };

                let mut detached: Vec<(String, String)> = Vec::new();
                let mut detached_id_set = std::collections::HashSet::new();
                let mut detached_node_ids = std::collections::HashSet::new();
                for (fid, path, quality_label, node_ids_raw) in file_rows {
                    if let Some(want_4k) = is_4k {
                        if is_4k_label(&quality_label) != want_4k {
                            continue;
                        }
                    }
                    if let Ok(nids) = serde_json::from_str::<Vec<String>>(&node_ids_raw) {
                        for nid in nids {
                            detached_node_ids.insert(nid);
                        }
                    }
                    detached_id_set.insert(fid.clone());
                    detached.push((fid, path));
                }

                if let Some(ids) = expected_file_ids {
                    let reviewed: std::collections::HashSet<_> = ids.iter().cloned().collect();
                    if ids.is_empty() || reviewed.len() != ids.len() || reviewed != detached_id_set {
                        return Err(MonarrError::Policy(
                            "catalog file selection changed, review current file IDs again".into(),
                        ));
                    }
                }
                // Delete ONLY selected DB media file rows (never disk, never transfers/seeds, never requests).
                for (fid, _path) in &detached {
                    tx.execute(
                        "DELETE FROM media_file_details WHERE media_file_id = ?1",
                        params![fid],
                    )
                    .map_err(db_err)?;
                    let affected = tx
                        .execute(
                            "DELETE FROM media_files
                             WHERE id = ?1 AND catalog_item_id = ?2 AND superseded IN (0, 1)",
                            params![fid, item_id],
                        )
                        .map_err(db_err)?;
                    if affected != 1 {
                        return Err(MonarrError::Policy(
                            "catalog file ownership changed during detach".into(),
                        ));
                    }
                }

                // Inspect remaining active (`superseded = 0`) files & their node links.
                let mut rem_stmt = tx
                    .prepare(
                        "SELECT f.id, COALESCE(d.node_ids_json, '[]')
                         FROM media_files f
                         LEFT JOIN media_file_details d ON d.media_file_id = f.id
                         WHERE f.catalog_item_id = ?1 AND f.superseded = 0
                         ORDER BY f.imported_at ASC, f.id ASC",
                    )
                    .map_err(db_err)?;
                let remaining_rows: Vec<(String, String)> = rem_stmt
                    .query_map(params![item_id], |r| Ok((r.get(0)?, r.get(1)?)))
                    .map_err(db_err)?
                    .collect::<std::result::Result<Vec<_>, _>>()
                    .map_err(db_err)?;
                drop(rem_stmt);

                let remaining_count = remaining_rows.len();
                let mut node_to_remaining_file: std::collections::HashMap<String, String> =
                    std::collections::HashMap::new();
                for (rem_fid, raw_nodes) in &remaining_rows {
                    if let Ok(nids) = serde_json::from_str::<Vec<String>>(raw_nodes) {
                        for nid in nids {
                            node_to_remaining_file
                                .entry(nid)
                                .or_insert_with(|| rem_fid.clone());
                        }
                    }
                }

                if item_kind == MediaKind::Tv {
                    let mut ep_stmt = tx
                        .prepare(
                            "SELECT id, monitored, status, domain_meta_json
                             FROM catalog_nodes
                             WHERE catalog_item_id = ?1 AND node_kind = 'episode'",
                        )
                        .map_err(db_err)?;
                    let episodes: Vec<(String, i64, String, String)> = ep_stmt
                        .query_map(params![item_id], |r| {
                            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
                        })
                        .map_err(db_err)?
                        .collect::<std::result::Result<Vec<_>, _>>()
                        .map_err(db_err)?;
                    drop(ep_stmt);

                    let mut total_monitored = 0usize;
                    let mut available_monitored = 0usize;
                    let mut any_available = false;

                    for (nid, ep_monitored, ep_status, raw_meta) in episodes {
                        let mut meta_val: Value =
                            serde_json::from_str(&raw_meta).unwrap_or_else(|_| json!({}));
                        if !meta_val.is_object() {
                            meta_val = json!({});
                        }
                        let linked_detached = meta_val
                            .get("episode_file_id")
                            .and_then(Value::as_str)
                            .is_some_and(|fid| detached_id_set.contains(fid))
                            || detached_node_ids.contains(&nid);

                        let effective_status = if linked_detached {
                            if let Some(repl_fid) = node_to_remaining_file.get(&nid) {
                                if let Some(obj) = meta_val.as_object_mut() {
                                    obj.insert("episode_file_id".into(), json!(repl_fid));
                                }
                                let meta_s = serde_json::to_string(&meta_val)
                                    .map_err(|e| MonarrError::Internal(e.to_string()))?;
                                tx.execute(
                                    "UPDATE catalog_nodes
                                     SET domain_meta_json = ?2, updated_at = ?3
                                     WHERE id = ?1",
                                    params![nid, meta_s, now_s],
                                )
                                .map_err(db_err)?;
                                "available".to_string()
                            } else {
                                if let Some(obj) = meta_val.as_object_mut() {
                                    obj.remove("episode_file_id");
                                }
                                let meta_s = serde_json::to_string(&meta_val)
                                    .map_err(|e| MonarrError::Internal(e.to_string()))?;
                                let next_ep_status = if ep_monitored != 0 {
                                    "wanted"
                                } else {
                                    "unmonitored"
                                };
                                tx.execute(
                                    "UPDATE catalog_nodes
                                     SET status = ?2, cutoff_met = 0, domain_meta_json = ?3, updated_at = ?4
                                     WHERE id = ?1",
                                    params![nid, next_ep_status, meta_s, now_s],
                                )
                                .map_err(db_err)?;
                                next_ep_status.to_string()
                            }
                        } else {
                            ep_status
                        };

                        let is_avail = effective_status.eq_ignore_ascii_case("available");
                        if is_avail {
                            any_available = true;
                        }
                        if ep_monitored != 0 {
                            total_monitored += 1;
                            if is_avail {
                                available_monitored += 1;
                            }
                        }
                    }

                    let next_item_status = if remaining_count == 0 {
                        if item_monitored != 0 {
                            "wanted"
                        } else {
                            "unmonitored"
                        }
                    } else if total_monitored > 0 && available_monitored >= total_monitored {
                        "available"
                    } else if any_available || remaining_count > 0 {
                        "partial"
                    } else if item_monitored != 0 {
                        "wanted"
                    } else {
                        "unmonitored"
                    };
                    tx.execute(
                        "UPDATE catalog_items SET status = ?2, updated_at = ?3 WHERE id = ?1",
                        params![item_id, next_item_status, now_s],
                    )
                    .map_err(db_err)?;
                } else if remaining_count == 0 {
                    let next_item_status = if item_monitored != 0 {
                        "wanted"
                    } else {
                        "unmonitored"
                    };
                    tx.execute(
                        "UPDATE catalog_items SET status = ?2, updated_at = ?3 WHERE id = ?1",
                        params![item_id, next_item_status, now_s],
                    )
                    .map_err(db_err)?;
                }

                tx.commit().map_err(db_err)?;
                Ok((detached, remaining_count))
            })
            .await?;

        let detached_ids: Vec<String> = detached_files.iter().map(|(fid, _)| fid.clone()).collect();
        for (fid, old_path) in detached_files {
            self.events
                .publish(monarr_core::MonarrEvent::MediaFileDeleted {
                    catalog_item_id: item.id.clone(),
                    media_file_id: fid,
                    old_path,
                    replaced_by_upgrade: false,
                    at: now,
                });
        }

        Ok(json!({
            "catalog_item_id": item.id,
            "kind": item.kind.as_str(),
            "detached_file_ids": detached_ids,
            "detached_count": detached_ids.len(),
            "remaining_files": remaining_files,
            "disk_preserved": true,
            "seeds_preserved": true,
        }))
    }
}

#[cfg(all(
    test,
    feature = "requests",
    feature = "media-library",
    feature = "media-tv",
    feature = "media-movies"
))]
mod tests {
    use super::*;
    use monarr_arr::ops::seerr::SubmitRequestInput;
    use monarr_core::{
        CatalogNode, CatalogNodeKind, NodeStatus, TransferBinding, TransferBindingState,
    };
    use monarr_db::{MediaFileDetailsRow, MediaFileEntry};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TestTempDir(PathBuf);

    impl TestTempDir {
        fn new(prefix: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let p = std::env::temp_dir().join(format!("{prefix}-{}-{n}", std::process::id()));
            let _ = std::fs::remove_dir_all(&p);
            std::fs::create_dir_all(&p).expect("create test temp dir");
            Self(p)
        }
    }

    impl Drop for TestTempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn detach_test_config(dir: &std::path::Path) -> MonarrConfig {
        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = dir.to_path_buf();
        cfg.general.db_path = Some(dir.join("monarr.db"));
        cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
        cfg.modules.web = false;
        cfg.modules.requests = true;
        cfg.modules.media_tv = true;
        cfg.modules.media_movies = true;
        cfg
    }

    #[tokio::test]
    async fn request_edit_keeps_season_zero_and_rejects_malformed_lists() {
        let tmp = TestTempDir::new("monarr-request-seasons");
        let mut cfg = detach_test_config(&tmp.0);
        cfg.arr.requests.auto_approve_default = false;
        cfg.arr.requests.auto_approve_tv = false;
        let rt = MonarrRuntime::build(cfg).await.unwrap();
        let pending = rt
            .seerr
            .submit_request(SubmitRequestInput {
                kind: MediaKind::Tv,
                title: "Specials".into(),
                external_id: None,
                requested_by: "alice".into(),
            })
            .await
            .unwrap();
        let edit = |seasons: Value| {
            rt.cp_seerr_edit_request(
                &pending.id,
                json!({"is_privileged_editor": true, "seasons": seasons}),
            )
        };
        let updated = edit(json!([1, 0, 0])).await.unwrap();
        assert_eq!(updated["season_numbers"], json!([0, 1]));
        for invalid in [
            json!([0, -1]),
            json!([0.5]),
            json!([2147483648_i64]),
            json!("0"),
        ] {
            assert!(matches!(edit(invalid).await, Err(MonarrError::Parse(_))));
        }
        let stored = rt.seerr.get_request(&pending.id).await.unwrap().unwrap();
        assert_eq!(stored.season_numbers, Some(vec![0, 1]));
        assert!(edit(json!([])).await.unwrap()["season_numbers"].is_null());
    }

    #[tokio::test]
    async fn user_manager_cannot_touch_admin_accounts_and_reset_needs_no_current_password() {
        let tmp = TestTempDir::new("monarr-seerr-user-guard");
        let rt = MonarrRuntime::build(detach_test_config(&tmp.0))
            .await
            .expect("build runtime");
        let mut ids = Vec::new();
        for (name, role) in [("guard-boss", "admin"), ("guard-bob", "requester")] {
            let user = rt
                .seerr_create_user(json!({
                    "username": name,
                    "email": format!("{name}@example.test"),
                    "password": "OldPass!2026",
                    "role": role,
                }))
                .await
                .expect("create user");
            ids.push(user["id"].as_str().unwrap().to_string());
        }
        let (boss, bob) = (&ids[0], &ids[1]);
        let new_pw = json!({ "newPassword": "NewPass!2026" });
        let refused = |r: Result<Value>| matches!(r, Err(MonarrError::Policy(m)) if m.starts_with("forbidden: only"));

        // A MANAGE_USERS caller (privileged, not stamped as admin) against an admin.
        for (section, patch) in [
            ("password", new_pw.clone()),
            ("main", json!({ "email": "evil@example.test" })),
            ("linked_accounts_plex_link", json!({ "authToken": "t" })),
        ] {
            let r = rt
                .seerr_user_settings_update(boss, section, patch, true)
                .await;
            assert!(refused(r), "{section} on an admin");
        }
        // Linking is refused on a non-admin as well.
        for section in [
            "linked_accounts_plex_link",
            "linked_accounts_jellyfin_unlink",
        ] {
            let r = rt
                .seerr_user_settings_update(bob, section, json!({ "authToken": "t" }), true)
                .await;
            assert!(refused(r), "{section} on a non-admin");
        }

        // Self-service still needs the current password.
        assert!(rt
            .seerr_user_settings_update(bob, "password", new_pw.clone(), false)
            .await
            .is_err());

        // A reset by someone else does not, and it signs the user out.
        let login = rt
            .seerr_authenticate_local("guard-bob", "OldPass!2026")
            .await
            .expect("old password works");
        let token = login["token"].as_str().unwrap().to_string();
        let valid = |v: Result<Value>| v.is_ok_and(|v| v["valid"] == json!(true));
        assert!(valid(rt.seerr_validate_session(&token).await));
        rt.seerr_user_settings_update(bob, "password", new_pw.clone(), true)
            .await
            .expect("reset without the current password");
        assert!(!valid(rt.seerr_validate_session(&token).await));
        rt.seerr_authenticate_local("guard-bob", "NewPass!2026")
            .await
            .expect("new password works");

        // A full admin may reset another admin.
        let mut stamped = new_pw;
        stamped["__actor_is_admin"] = json!(true);
        rt.seerr_user_settings_update(boss, "password", stamped, true)
            .await
            .expect("admin resets an admin");
    }

    #[tokio::test]
    async fn cp_detach_catalog_item_files_detaches_uuid_db_file_and_preserves_disk_seeds_siblings_and_requests(
    ) {
        let tmp = TestTempDir::new("monarr-seerr-detach-ok");
        let rt = MonarrRuntime::build(detach_test_config(&tmp.0))
            .await
            .expect("build runtime");
        let now = Utc::now();

        let tv_dir = tmp.0.join("tv").join("Severance");
        let movie_dir = tmp.0.join("movies").join("Fight Club");
        std::fs::create_dir_all(&tv_dir).unwrap();
        std::fs::create_dir_all(&movie_dir).unwrap();
        let tv_file_path = tv_dir.join("Severance.S01E01.1080p.mkv");
        let sibling_file_path = movie_dir.join("Fight.Club.1999.1080p.mkv");
        std::fs::write(&tv_file_path, b"tv-video-bytes").unwrap();
        std::fs::write(&sibling_file_path, b"movie-video-bytes").unwrap();

        let tv_item = CatalogItem {
            id: "cat-tv-severance".to_string(),
            kind: MediaKind::Tv,
            title: "Severance".to_string(),
            year: Some(2022),
            external_id: Some("tmdb:95396".to_string()),
            monitored: true,
            quality_profile: "HD-1080p".to_string(),
            root_path: tmp.0.join("tv"),
            status: "available".to_string(),
            metadata_json: json!({ "tmdb_id": 95396 }),
            created_at: now,
            updated_at: now,
        };
        let sibling_movie = CatalogItem {
            id: "cat-movie-fightclub".to_string(),
            kind: MediaKind::Movie,
            title: "Fight Club".to_string(),
            year: Some(1999),
            external_id: Some("tmdb:550".to_string()),
            monitored: true,
            quality_profile: "HD-1080p".to_string(),
            root_path: tmp.0.join("movies"),
            status: "available".to_string(),
            metadata_json: json!({ "tmdb_id": 550 }),
            created_at: now,
            updated_at: now,
        };
        rt.db.upsert_catalog_item(&tv_item).await.unwrap();
        rt.db.upsert_catalog_item(&sibling_movie).await.unwrap();

        let tv_mf_id = "mf-uuid-9b2f8c7a-1111-4000-8000-000000000001".to_string();
        let sibling_mf_id = "mf-uuid-9b2f8c7a-2222-4000-8000-000000000002".to_string();
        rt.db
            .insert_media_file(&MediaFileEntry {
                id: tv_mf_id.clone(),
                catalog_item_id: tv_item.id.clone(),
                path: tv_file_path.clone(),
                size_bytes: 14,
                dev: 1,
                ino: 101,
                quality_label: "WEBDL-1080p".to_string(),
                score: 100,
                source_info_hash: Some("aabbccddeeff00112233445566778899aabbccdd".to_string()),
                imported_at: now,
            })
            .await
            .unwrap();
        rt.db
            .insert_media_file(&MediaFileEntry {
                id: sibling_mf_id.clone(),
                catalog_item_id: sibling_movie.id.clone(),
                path: sibling_file_path.clone(),
                size_bytes: 17,
                dev: 1,
                ino: 102,
                quality_label: "Bluray-1080p".to_string(),
                score: 120,
                source_info_hash: None,
                imported_at: now,
            })
            .await
            .unwrap();

        let ep_node = CatalogNode {
            id: "node-tv-s01e01".to_string(),
            catalog_item_id: tv_item.id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(1),
            secondary_index: Some(1),
            title: "Good News About Hell".to_string(),
            monitored: true,
            air_or_release_at: Some(now),
            status: NodeStatus::Available,
            cutoff_met: true,
            domain_meta: json!({ "episode_file_id": tv_mf_id }),
            created_at: now,
            updated_at: now,
        };
        rt.db.upsert_catalog_node(&ep_node).await.unwrap();
        rt.db
            .upsert_media_file_details(&MediaFileDetailsRow {
                media_file_id: tv_mf_id.clone(),
                node_ids: vec![ep_node.id.clone()],
                quality_json: json!({ "name": "WEBDL-1080p" }),
                custom_formats_json: json!([]),
                release_group: Some("NTb".to_string()),
                scene_name: None,
                edition: None,
                languages_json: json!(["English"]),
                original_file_path: None,
                updated_at: now,
            })
            .await
            .unwrap();

        // Seed protected HnR seed transfer binding + active request.
        rt.db
            .upsert_transfer_binding(&TransferBinding {
                id: "tb-hnr-1".to_string(),
                info_hash: "aabbccddeeff00112233445566778899aabbccdd".to_string(),
                catalog_item_id: tv_item.id.clone(),
                node_ids: vec![ep_node.id.clone()],
                indexer_id: Some("btn".to_string()),
                release_title: "Severance.S01E01.1080p.WEB-DL".to_string(),
                grab_score: Some(100),
                grab_cf_score: 0,
                grab_explanation: json!({}),
                state: TransferBindingState::Seeding,
                hnr_protected: true,
                blocklisted: false,
                blocklist_reason: None,
                created_at: now,
                updated_at: now,
            })
            .await
            .unwrap();
        let active_req = rt
            .seerr
            .submit_request(SubmitRequestInput {
                kind: MediaKind::Tv,
                title: "Severance".to_string(),
                external_id: Some("tmdb:95396".to_string()),
                requested_by: "alice".to_string(),
            })
            .await
            .unwrap();

        // Prove the exact bug Codex flagged: `native_library_files_list` projects numeric compat `id` (u64),
        // NOT the real SQLite string `media_files.id`!
        let compat_files =
            ControlPlane::native_library_files_list(rt.as_ref(), Some(&tv_item.id), None)
                .await
                .unwrap();
        let compat_arr = compat_files
            .as_array()
            .or_else(|| compat_files.get("files").and_then(Value::as_array))
            .expect("compat files array");
        assert_eq!(compat_arr.len(), 1);
        assert!(
            compat_arr[0]["id"].is_u64(),
            "native_library_files_list returns numeric compat id, got: {}",
            compat_arr[0]
        );

        // A new or different file cannot ride along with an older approval.
        let stale = rt
            .detach_catalog_item_files_reviewed(&tv_item.id, None, &["old-id".into()])
            .await;
        assert!(matches!(stale, Err(MonarrError::Policy(_))));
        assert_eq!(
            rt.db
                .list_media_files(Some(tv_item.id.clone()))
                .await
                .unwrap()
                .len(),
            1
        );
        let report = rt
            .detach_catalog_item_files_reviewed(&tv_item.id, None, std::slice::from_ref(&tv_mf_id))
            .await
            .expect("detach succeeds");
        assert_eq!(report["catalog_item_id"], json!(tv_item.id));
        assert_eq!(report["detached_count"], json!(1));
        assert_eq!(report["detached_file_ids"], json!([tv_mf_id]));
        assert_eq!(report["remaining_files"], json!(0));
        assert_eq!(report["disk_preserved"], json!(true));
        assert_eq!(report["seeds_preserved"], json!(true));

        // 1. Target media_files row removed & episode + item statuses reset to wanted.
        assert!(rt
            .db
            .list_media_files(Some(tv_item.id.clone()))
            .await
            .unwrap()
            .is_empty());
        let updated_ep = rt
            .db
            .list_catalog_nodes(&tv_item.id)
            .await
            .unwrap()
            .into_iter()
            .find(|n| n.id == ep_node.id)
            .unwrap();
        assert_eq!(updated_ep.status, NodeStatus::Wanted);
        assert!(!updated_ep.cutoff_met);
        assert!(updated_ep.domain_meta.get("episode_file_id").is_none());
        let updated_item = rt.db.get_catalog_item(&tv_item.id).await.unwrap().unwrap();
        assert_eq!(updated_item.status, "wanted");

        // 2. Disk file, protected seed binding, sibling item file, active request, and Seerr media entry are ALL preserved!
        assert!(tv_file_path.exists(), "disk file must remain untouched");
        assert!(sibling_file_path.exists());
        let bindings = rt
            .db
            .list_transfer_bindings_for_item(&tv_item.id)
            .await
            .unwrap();
        assert_eq!(bindings.len(), 1);
        assert!(bindings[0].hnr_protected);
        let sibling_files = rt
            .db
            .list_media_files(Some(sibling_movie.id.clone()))
            .await
            .unwrap();
        assert_eq!(sibling_files.len(), 1);
        assert_eq!(sibling_files[0].id, sibling_mf_id);
        assert!(rt
            .seerr
            .get_request(&active_req.id)
            .await
            .unwrap()
            .is_some());
        let seerr_media = rt.cp_seerr_media_list().await.unwrap();
        assert!(
            seerr_media
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["id"] == json!(tv_item.id)),
            "Seerr media entry must NOT be erased by file detach"
        );

        rt.root_cancel.cancel();
        rt.core_cancel.cancel();
    }

    #[tokio::test]
    async fn cp_detach_catalog_item_files_fails_closed_on_lock_ambiguity_unknown_and_db_error() {
        let tmp = TestTempDir::new("monarr-seerr-detach-failclosed");
        let rt = MonarrRuntime::build(detach_test_config(&tmp.0))
            .await
            .expect("build runtime");
        let now = Utc::now();

        // Seed Movie and TV sharing the same numeric TMDB ID (777) -> ambiguous!
        let m_item = CatalogItem {
            id: "cat-movie-777".to_string(),
            kind: MediaKind::Movie,
            title: "Shared 777 Movie".to_string(),
            year: Some(2020),
            external_id: Some("tmdb:777".to_string()),
            monitored: true,
            quality_profile: "HD-1080p".to_string(),
            root_path: tmp.0.join("movies"),
            status: "available".to_string(),
            metadata_json: json!({ "tmdb_id": 777 }),
            created_at: now,
            updated_at: now,
        };
        let t_item = CatalogItem {
            id: "cat-tv-777".to_string(),
            kind: MediaKind::Tv,
            title: "Shared 777 Show".to_string(),
            year: Some(2020),
            external_id: Some("tmdb:777".to_string()),
            monitored: true,
            quality_profile: "HD-1080p".to_string(),
            root_path: tmp.0.join("tv"),
            status: "available".to_string(),
            metadata_json: json!({ "tmdb_id": 777 }),
            created_at: now,
            updated_at: now,
        };
        rt.db.upsert_catalog_item(&m_item).await.unwrap();
        rt.db.upsert_catalog_item(&t_item).await.unwrap();
        rt.db
            .insert_media_file(&MediaFileEntry {
                id: "mf-m-777".to_string(),
                catalog_item_id: m_item.id.clone(),
                path: tmp.0.join("movies/m777.mkv"),
                size_bytes: 10,
                dev: 1,
                ino: 201,
                quality_label: "1080p".to_string(),
                score: 50,
                source_info_hash: None,
                imported_at: now,
            })
            .await
            .unwrap();
        rt.db
            .insert_media_file(&MediaFileEntry {
                id: "mf-t-777".to_string(),
                catalog_item_id: t_item.id.clone(),
                path: tmp.0.join("tv/t777.mkv"),
                size_bytes: 10,
                dev: 1,
                ino: 202,
                quality_label: "1080p".to_string(),
                score: 50,
                source_info_hash: None,
                imported_at: now,
            })
            .await
            .unwrap();

        // 1. Ambiguous numeric TMDB ID -> Policy error, zero mutations!
        let err = rt
            .cp_detach_catalog_item_files("777", None)
            .await
            .unwrap_err();
        assert!(
            matches!(err, MonarrError::Policy(ref m) if m.contains("ambiguous")),
            "expected ambiguous policy error, got: {err:?}"
        );
        assert_eq!(
            rt.db
                .list_media_files(Some(m_item.id.clone()))
                .await
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            rt.db
                .list_media_files(Some(t_item.id.clone()))
                .await
                .unwrap()
                .len(),
            1
        );

        // 2. Unknown ID -> NotFound!
        let err = rt
            .cp_detach_catalog_item_files("nonexistent-id", None)
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::NotFound(_)), "got: {err:?}");

        // 3. `lock_runtime_mutations = true` -> Policy error, zero mutations!
        rt.config.write().await.general.lock_runtime_mutations = true;
        let err = rt
            .cp_detach_catalog_item_files(&m_item.id, None)
            .await
            .unwrap_err();
        assert!(
            matches!(err, MonarrError::Policy(ref m) if m.contains("locked")),
            "expected mutation lock error, got: {err:?}"
        );
        assert_eq!(
            rt.db
                .list_media_files(Some(m_item.id.clone()))
                .await
                .unwrap()
                .len(),
            1
        );
        rt.config.write().await.general.lock_runtime_mutations = false;

        // 4. SQLite read failure (`DROP TABLE media_files`) -> Database error (never swallowed!).
        rt.db
            .with_conn(|conn| {
                conn.execute_batch("DROP TABLE media_file_details; DROP TABLE media_files;")
                    .map_err(db_err)
            })
            .await
            .unwrap();
        let err = rt
            .cp_detach_catalog_item_files(&m_item.id, None)
            .await
            .unwrap_err();
        assert!(
            matches!(err, MonarrError::Database(_)),
            "expected Database error on dropped media_files table, got: {err:?}"
        );

        rt.root_cancel.cancel();
        rt.core_cancel.cancel();
    }
}
