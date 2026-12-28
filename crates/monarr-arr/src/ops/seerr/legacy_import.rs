use super::auth::{
    allocate_unique_username_tx, login_identifier_taken_tx, ExternalAuthProvider,
    ExternalIdentityBinding, Permission, PermissionFlags, SeerrUserRecord, UserRole,
};
use super::{
    normalize_requested_seasons, upsert_full_media_request_tx, RequestStatus, RequestsEngine,
};
use chrono::{DateTime, Utc};
use monarr_core::{MediaKind, MediaRequestRecord, MonarrError, Result};
use monarr_db::rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use uuid::Uuid;

const LEGACY_KV_PREFIX: &str = "seerr.legacy.v1.";
const EXT_ID_KV_PREFIX: &str = "seerr.ext_id.v1.";
const USER_EXT_IDS_KV_PREFIX: &str = "seerr.user_ext_ids.v1.";

/// Detached legacy request-portal product being staged or imported.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LegacySeerrSource {
    Overseerr,
    Jellyseerr,
    Ombi,
}

impl LegacySeerrSource {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Overseerr => "overseerr",
            Self::Jellyseerr => "jellyseerr",
            Self::Ombi => "ombi",
        }
    }
}

/// Staged legacy user record from an Overseerr or Jellyseerr snapshot.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LegacySeerrUser {
    pub source_user_id: String,
    pub username: String,
    pub display_name: Option<String>,
    pub email: Option<String>,
    pub provider: Option<ExternalAuthProvider>,
    pub server_instance: Option<String>,
    pub remote_user_id: Option<String>,
    #[serde(default)]
    pub role: UserRole,
    #[serde(default)]
    pub allow_4k: bool,
    pub movie_quota_limit: Option<u32>,
    pub tv_quota_limit: Option<u32>,
    /// Unresolved or ambiguous identities are quarantined with zero active grants.
    pub resolved: bool,
}

/// Staged legacy request record from an Overseerr or Jellyseerr snapshot.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LegacySeerrRequest {
    pub source_request_id: String,
    pub source_user_id: Option<String>,
    pub requested_by: String,
    pub kind: MediaKind,
    pub title: String,
    pub year: Option<u16>,
    pub tmdb_id: Option<u64>,
    pub tvdb_id: Option<u64>,
    pub external_id: Option<String>,
    pub season_numbers: Option<Vec<i32>>,
    #[serde(default)]
    pub seasons_available: Vec<i32>,
    #[serde(default)]
    pub is_4k: bool,
    pub status: String,
    pub quality_profile: Option<String>,
    pub root_path: Option<String>,
    pub approved_by: Option<String>,
    pub declined_reason: Option<String>,
    pub note: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Complete detached Overseerr or Jellyseerr import batch scoped to one source instance.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LegacySeerrImportBatch {
    pub source: LegacySeerrSource,
    pub source_instance: String,
    pub users: Vec<LegacySeerrUser>,
    pub requests: Vec<LegacySeerrRequest>,
}

/// Dry-run or apply summary for a legacy Seerr import batch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LegacySeerrImportReport {
    pub dry_run: bool,
    pub source: LegacySeerrSource,
    pub source_instance: String,
    pub users_created: usize,
    pub users_skipped_existing: usize,
    pub users_quarantined: Vec<String>,
    pub requests_created: usize,
    pub requests_skipped_existing: usize,
    pub requests_quarantined: Vec<String>,
    pub counts_by_status: BTreeMap<String, usize>,
    pub provision_calls_triggered: usize,
}

fn validate_instance(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 128 || trimmed.chars().any(char::is_control) {
        return Err(MonarrError::Parse(
            "source_instance must be 1..=128 printable characters".into(),
        ));
    }
    Ok(trimmed.to_string())
}

fn legacy_kv_key(
    source: LegacySeerrSource,
    kind: &str,
    source_instance: &str,
    source_id: &str,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"seerr-legacy-v1\0");
    hasher.update(source.as_str().as_bytes());
    hasher.update(b"\0");
    hasher.update(kind.as_bytes());
    hasher.update(b"\0");
    hasher.update(source_instance.as_bytes());
    hasher.update(b"\0");
    hasher.update(source_id.as_bytes());
    format!(
        "{LEGACY_KV_PREFIX}{}.{}.{}",
        source.as_str(),
        kind,
        hex::encode(hasher.finalize())
    )
}

fn ext_id_kv_key(
    provider: ExternalAuthProvider,
    server_instance: &str,
    remote_user_id: &str,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"seerr-ext-id-v1\0");
    hasher.update(provider.as_str().as_bytes());
    hasher.update(b"\0");
    hasher.update(server_instance.as_bytes());
    hasher.update(b"\0");
    hasher.update(remote_user_id.as_bytes());
    format!(
        "{EXT_ID_KV_PREFIX}{}.{}",
        provider.as_str(),
        hex::encode(hasher.finalize())
    )
}

fn load_kv_json(conn: &Connection, key: &str) -> Result<Option<Value>> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT value_json FROM kv_settings WHERE key = ?1",
            params![key],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| MonarrError::Database(e.to_string()))?;
    match raw {
        None => Ok(None),
        Some(s) => serde_json::from_str(&s)
            .map(Some)
            .map_err(|e| MonarrError::Database(format!("corrupt kv_settings '{key}': {e}"))),
    }
}

fn upsert_kv(conn: &Connection, key: &str, val: &Value, now_s: &str) -> Result<()> {
    let serialized =
        serde_json::to_string(val).map_err(|e| MonarrError::Internal(e.to_string()))?;
    conn.execute(
        "INSERT INTO kv_settings (key, value_json, updated_at)
         VALUES (?1, ?2, ?3)
         ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json, updated_at = excluded.updated_at",
        params![key, serialized, now_s],
    )
    .map_err(|e| MonarrError::Database(e.to_string()))?;
    Ok(())
}

fn is_valid_legacy_user(u: &LegacySeerrUser) -> bool {
    if !u.resolved || u.source_user_id.trim().is_empty() || u.username.trim().is_empty() {
        return false;
    }
    if u.username.len() > 64 || u.username.chars().any(char::is_control) {
        return false;
    }
    if u.provider.is_some() {
        let srv_ok = u
            .server_instance
            .as_deref()
            .map(str::trim)
            .is_some_and(|s| !s.is_empty() && !s.chars().any(char::is_control));
        let rid_ok = u
            .remote_user_id
            .as_deref()
            .map(str::trim)
            .is_some_and(|s| !s.is_empty() && !s.chars().any(char::is_control));
        if !srv_ok || !rid_ok {
            return false;
        }
    }
    true
}

fn legacy_media_status_and_provision(status: RequestStatus) -> (&'static str, &'static str) {
    match status {
        RequestStatus::Pending => ("pending", "none"),
        RequestStatus::Approved | RequestStatus::Processing => ("processing", "done"),
        RequestStatus::PartiallyAvailable => ("partially_available", "done"),
        RequestStatus::Available => ("available", "done"),
        RequestStatus::Declined => ("declined", "none"),
        RequestStatus::Failed => ("failed", "none"),
    }
}

fn run_legacy_import_tx(
    conn: &Connection,
    batch: &LegacySeerrImportBatch,
    source_instance: &str,
    dry_run: bool,
) -> Result<LegacySeerrImportReport> {
    let now = Utc::now();
    let now_s = now.to_rfc3339();
    let mut report = LegacySeerrImportReport {
        dry_run,
        source: batch.source,
        source_instance: source_instance.to_string(),
        users_created: 0,
        users_skipped_existing: 0,
        users_quarantined: Vec::new(),
        requests_created: 0,
        requests_skipped_existing: 0,
        requests_quarantined: Vec::new(),
        counts_by_status: BTreeMap::new(),
        provision_calls_triggered: 0,
    };

    let mut source_to_local_user: HashMap<String, (String, String)> = HashMap::new();
    let mut quarantined_source_users: HashMap<String, ()> = HashMap::new();
    let mut seen_user_kv_keys: HashSet<String> = HashSet::new();
    let mut seen_ext_id_keys: HashSet<String> = HashSet::new();
    let mut seen_req_kv_keys: HashSet<String> = HashSet::new();

    for user in &batch.users {
        let src_uid = user.source_user_id.trim();
        let basic_identity_ok = !src_uid.is_empty()
            && !user.username.trim().is_empty()
            && user.username.trim().len() <= 64;
        if batch.source == LegacySeerrSource::Ombi
            && (user.role != UserRole::Viewer || user.allow_4k)
        {
            return Err(MonarrError::Policy(format!(
                "ombi moderated import permits Viewer zero-grant users only ('{}')",
                user.username.trim()
            )));
        }
        let allow_disabled_ombi_unmapped =
            batch.source == LegacySeerrSource::Ombi && basic_identity_ok && !user.resolved;
        if !allow_disabled_ombi_unmapped && !is_valid_legacy_user(user) {
            let label = if src_uid.is_empty() {
                user.username.trim().to_string()
            } else {
                src_uid.to_string()
            };
            report.users_quarantined.push(label);
            if !src_uid.is_empty() {
                quarantined_source_users.insert(src_uid.to_string(), ());
            }
            continue;
        }
        if allow_disabled_ombi_unmapped {
            report.users_quarantined.push(src_uid.to_string());
        }

        let kv_key = legacy_kv_key(batch.source, "user", source_instance, src_uid);
        if seen_user_kv_keys.contains(&kv_key) {
            report.users_skipped_existing += 1;
            continue;
        }
        if let Some(existing) = load_kv_json(conn, &kv_key)? {
            if let Some(local_uid) = existing.get("local_user_id").and_then(Value::as_str) {
                let stored_uname: Option<String> = conn
                    .query_row(
                        "SELECT username FROM users WHERE id = ?1",
                        params![local_uid],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                if let Some(uname) = stored_uname {
                    report.users_skipped_existing += 1;
                    source_to_local_user
                        .insert(src_uid.to_string(), (local_uid.to_string(), uname));
                    continue;
                }
            }
        }

        // Check if an existing server-scoped external identity already owns this remote account.
        if let (Some(provider), Some(srv), Some(rid)) = (
            user.provider,
            user.server_instance.as_deref().map(str::trim),
            user.remote_user_id.as_deref().map(str::trim),
        ) {
            let ext_key = ext_id_kv_key(provider, srv, rid);
            if seen_ext_id_keys.contains(&ext_key) {
                report.users_skipped_existing += 1;
                seen_user_kv_keys.insert(kv_key);
                continue;
            }
            if let Some(ext_val) = load_kv_json(conn, &ext_key)? {
                if let Ok(binding) = serde_json::from_value::<ExternalIdentityBinding>(ext_val) {
                    let stored_uname: Option<String> = conn
                        .query_row(
                            "SELECT username FROM users WHERE id = ?1",
                            params![binding.user_id],
                            |r| r.get(0),
                        )
                        .optional()
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    if let Some(uname) = stored_uname {
                        if !dry_run {
                            upsert_kv(
                                conn,
                                &kv_key,
                                &json!({
                                    "local_user_id": binding.user_id,
                                    "source_user_id": src_uid,
                                }),
                                &now_s,
                            )?;
                        }
                        report.users_skipped_existing += 1;
                        source_to_local_user.insert(src_uid.to_string(), (binding.user_id, uname));
                        continue;
                    }
                }
            }
        }

        let new_uid = Uuid::new_v4().to_string();
        let base_uname = user.username.trim();
        let username = if dry_run {
            base_uname.to_string()
        } else {
            allocate_unique_username_tx(conn, base_uname)?
        };
        report.users_created += 1;
        seen_user_kv_keys.insert(kv_key.clone());
        if let (Some(provider), Some(srv), Some(rid)) = (
            user.provider,
            user.server_instance.as_deref().map(str::trim),
            user.remote_user_id.as_deref().map(str::trim),
        ) {
            seen_ext_id_keys.insert(ext_id_kv_key(provider, srv, rid));
        }
        source_to_local_user.insert(src_uid.to_string(), (new_uid.clone(), username.clone()));

        if dry_run {
            continue;
        }

        let effective_role = if batch.source == LegacySeerrSource::Ombi {
            UserRole::Viewer
        } else {
            user.role
        };
        let perms = if batch.source == LegacySeerrSource::Ombi {
            PermissionFlags::NONE
        } else {
            let mut p = PermissionFlags::default_for_role(effective_role);
            if user.allow_4k {
                p.grant(Permission::Request4k);
            }
            p
        };
        let user_enabled = batch.source != LegacySeerrSource::Ombi || user.resolved;
        let email = user
            .email
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && s.contains('@') && !s.chars().any(char::is_whitespace))
            .map(ToOwned::to_owned);
        let safe_email = if !user_enabled {
            None
        } else {
            match email {
                Some(ref em) => {
                    if login_identifier_taken_tx(conn, em, None)? {
                        None
                    } else {
                        email
                    }
                }
                None => None,
            }
        };
        let auth_provider = user
            .provider
            .map(|p| p.as_str().to_string())
            .unwrap_or_else(|| "local".to_string());
        let rec = SeerrUserRecord {
            id: new_uid.clone(),
            username: username.clone(),
            email: safe_email,
            display_name: user
                .display_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .or_else(|| Some(base_uname.to_string())),
            role: effective_role,
            permissions: perms,
            auth_provider,
            plex_user_id: None,
            plex_username: None,
            plex_thumb_url: None,
            movie_quota_limit: user.movie_quota_limit,
            movie_quota_days: 7,
            tv_quota_limit: user.tv_quota_limit,
            tv_quota_days: 7,
            auto_approve_movies: perms.contains(Permission::AutoApprove),
            auto_approve_tv: perms.contains(Permission::AutoApprove),
            auto_approve_4k: perms.contains(Permission::AutoApprove4k),
            allow_4k_requests: (batch.source != LegacySeerrSource::Ombi)
                && (user.allow_4k || perms.contains(Permission::Request4k)),
            notify_prefs_json: json!({ "permissions": perms.bits() }),
            enabled: user_enabled,
            created_at: now,
            updated_at: now,
            last_login_at: None,
        };

        // Nonportable legacy passwords are never imported; password_hash remains NULL
        // until the user reauthenticates or resets their password.
        let notify_s =
            serde_json::to_string(&rec.notify_prefs_json).unwrap_or_else(|_| "{}".to_string());
        conn.execute(
            "INSERT INTO users (
                id, username, email, display_name, password_hash, role, auth_provider,
                plex_user_id, plex_username, plex_thumb_url,
                movie_quota_limit, movie_quota_days, tv_quota_limit, tv_quota_days,
                auto_approve_movies, auto_approve_tv, auto_approve_4k, allow_4k_requests,
                notify_prefs_json, enabled, created_at, updated_at, last_login_at
             ) VALUES (?1, ?2, ?3, ?4, NULL, ?5, ?6, NULL, NULL, NULL, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, NULL)",
            params![
                rec.id,
                rec.username,
                rec.email,
                rec.display_name,
                rec.role.as_str(),
                rec.auth_provider,
                rec.movie_quota_limit.map(i64::from),
                i64::from(rec.movie_quota_days),
                rec.tv_quota_limit.map(i64::from),
                i64::from(rec.tv_quota_days),
                i64::from(rec.auto_approve_movies),
                i64::from(rec.auto_approve_tv),
                i64::from(rec.auto_approve_4k),
                i64::from(rec.allow_4k_requests),
                notify_s,
                i64::from(rec.enabled),
                now_s,
                now_s,
            ],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;

        if let (Some(provider), Some(srv), Some(rid)) = (
            user.provider,
            user.server_instance.as_deref().map(str::trim),
            user.remote_user_id.as_deref().map(str::trim),
        ) {
            let binding = ExternalIdentityBinding {
                user_id: new_uid.clone(),
                provider,
                server_instance: srv.to_string(),
                remote_user_id: rid.to_string(),
                remote_username: base_uname.to_string(),
                linked_at: now,
            };
            let ext_key = ext_id_kv_key(provider, srv, rid);
            let binding_val =
                serde_json::to_value(&binding).map_err(|e| MonarrError::Internal(e.to_string()))?;
            upsert_kv(conn, &ext_key, &binding_val, &now_s)?;
            let rev_key = format!("{USER_EXT_IDS_KV_PREFIX}{new_uid}");
            upsert_kv(conn, &rev_key, &json!([binding]), &now_s)?;
        }

        upsert_kv(
            conn,
            &kv_key,
            &json!({
                "local_user_id": new_uid,
                "source_user_id": src_uid,
            }),
            &now_s,
        )?;
    }

    for req in &batch.requests {
        let src_rid = req.source_request_id.trim();
        if batch.source == LegacySeerrSource::Ombi
            && !matches!(req.kind, MediaKind::Movie | MediaKind::Tv)
        {
            report.requests_quarantined.push(src_rid.to_string());
            continue;
        }
        req.kind.ensure_public_catalog()?;
        let title = req.title.trim();
        if src_rid.is_empty() || title.is_empty() {
            report.requests_quarantined.push(src_rid.to_string());
            continue;
        }
        let Some(parsed_status) = RequestStatus::parse(&req.status) else {
            report.requests_quarantined.push(src_rid.to_string());
            continue;
        };

        let resolved_owner = match req.source_user_id.as_deref().map(str::trim) {
            Some(sid) if !sid.is_empty() => {
                if quarantined_source_users.contains_key(sid) {
                    report.requests_quarantined.push(src_rid.to_string());
                    continue;
                }
                if let Some((uid, uname)) = source_to_local_user.get(sid) {
                    Some((uid.clone(), uname.clone()))
                } else {
                    let u_kv = legacy_kv_key(batch.source, "user", source_instance, sid);
                    let existing_uid = load_kv_json(conn, &u_kv)?.and_then(|v| {
                        v.get("local_user_id")
                            .and_then(Value::as_str)
                            .map(ToOwned::to_owned)
                    });
                    match existing_uid {
                        Some(uid) => {
                            let uname: Option<String> = conn
                                .query_row(
                                    "SELECT username FROM users WHERE id = ?1",
                                    params![uid],
                                    |r| r.get(0),
                                )
                                .optional()
                                .map_err(|e| MonarrError::Database(e.to_string()))?;
                            match uname {
                                Some(u) => Some((uid, u)),
                                None => {
                                    report.requests_quarantined.push(src_rid.to_string());
                                    continue;
                                }
                            }
                        }
                        None => {
                            report.requests_quarantined.push(src_rid.to_string());
                            continue;
                        }
                    }
                }
            }
            _ => None,
        };

        let kv_key = legacy_kv_key(batch.source, "req", source_instance, src_rid);
        if seen_req_kv_keys.contains(&kv_key) {
            let st_key = parsed_status.as_str().to_string();
            report.requests_skipped_existing += 1;
            *report.counts_by_status.entry(st_key).or_insert(0) += 1;
            continue;
        }
        if let Some(existing) = load_kv_json(conn, &kv_key)? {
            if let Some(local_rid) = existing.get("local_request_id").and_then(Value::as_str) {
                let stored_status: Option<String> = conn
                    .query_row(
                        "SELECT status FROM media_requests WHERE id = ?1",
                        params![local_rid],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                if let Some(st) = stored_status {
                    report.requests_skipped_existing += 1;
                    *report.counts_by_status.entry(st).or_insert(0) += 1;
                    continue;
                }
            }
        }

        if let Some(rp) = req
            .root_path
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            super::validate_request_override_scope(true, None, Some(rp))?;
        }
        let requested_seasons = normalize_requested_seasons(req.kind, req.season_numbers.clone())?;
        let status_str = parsed_status.as_str().to_string();
        let (media_status, provision_state) = legacy_media_status_and_provision(parsed_status);

        *report
            .counts_by_status
            .entry(status_str.clone())
            .or_insert(0) += 1;
        report.requests_created += 1;
        seen_req_kv_keys.insert(kv_key.clone());

        if dry_run {
            continue;
        }

        let (user_id, requested_by) = match resolved_owner {
            Some((uid, uname)) => (Some(uid), uname),
            None => (
                None,
                if req.requested_by.trim().is_empty() {
                    format!("{}:{}", batch.source.as_str(), source_instance)
                } else {
                    req.requested_by.trim().to_string()
                },
            ),
        };
        let external_id = req
            .external_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| req.tmdb_id.map(|id| format!("tmdb:{id}")))
            .or_else(|| req.tvdb_id.map(|id| format!("tvdb:{id}")));

        let local_rid = Uuid::new_v4().to_string();
        let record = MediaRequestRecord {
            id: local_rid.clone(),
            kind: req.kind,
            title: title.to_string(),
            external_id,
            requested_by: requested_by.clone(),
            status: status_str.clone(),
            catalog_item_id: None,
            created_at: req.created_at,
            updated_at: req.updated_at,
            user_id: user_id.clone(),
            tmdb_id: req.tmdb_id,
            tvdb_id: req.tvdb_id,
            season_numbers: requested_seasons,
            seasons_available: req.seasons_available.clone(),
            quality_profile: req
                .quality_profile
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned),
            root_path: req
                .root_path
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned),
            is_4k: req.is_4k,
            note: req
                .note
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned),
            approved_by: req
                .approved_by
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned),
            declined_reason: req
                .declined_reason
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned),
            media_status: media_status.to_string(),
            plex_rating_key: None,
            poster_url: None,
            year: req.year,
        };

        upsert_full_media_request_tx(conn, &record)?;

        // Record reservation with `provision = 'done'` or `'none'` — never `'pending'` —
        // so imported pending or fulfilled rows never trigger duplicate provisioning grabs.
        let (principal_kind, principal_val) = match user_id.as_deref() {
            Some(uid) => ("user", uid),
            None => ("label", requested_by.as_str()),
        };
        conn.execute(
            "INSERT INTO request_reservations (
                request_id, principal_kind, principal, idempotency_key, fingerprint,
                provision, created_at, updated_at
             ) VALUES (?1, ?2, ?3, NULL, ?4, ?5, ?6, ?7)",
            params![
                local_rid,
                principal_kind,
                principal_val,
                format!(
                    "legacy:{}:{}:{}",
                    batch.source.as_str(),
                    source_instance,
                    src_rid
                ),
                provision_state,
                req.created_at.to_rfc3339(),
                now_s,
            ],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;

        upsert_kv(
            conn,
            &kv_key,
            &json!({
                "local_request_id": local_rid,
                "source_request_id": src_rid,
                "status": status_str,
            }),
            &now_s,
        )?;
    }

    Ok(report)
}

impl RequestsEngine {
    /// Load staged Ombi users and moderated requests from a read-only `ombi_staging_*`
    /// SQLite database (`harvesters::ombi`), enforcing zero-grant invariants (`permissions == 0`,
    /// `grants_count == 0`), disabled zero-grant fallback for unmapped/colliding principals, and
    /// faithful mapping of moderation decisions (`approved`, `denied`, `conflict`, `pending`,
    /// `available`).
    pub fn load_ombi_staged_batch(
        staged_db_path: &std::path::Path,
        source_instance: &str,
    ) -> Result<LegacySeerrImportBatch> {
        let instance = validate_instance(source_instance)?;
        let flags = monarr_db::rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
            | monarr_db::rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(staged_db_path, flags)
            .map_err(|e| MonarrError::Database(format!("open ombi staged db: {e}")))?;

        let mut raw_users: Vec<(String, String, Option<String>, i64, i64)> = Vec::new();
        let mut u_stmt = conn
            .prepare(
                "SELECT source_user_id, username, email, permissions, grants_count
                 FROM ombi_staging_users
                 ORDER BY rowid ASC",
            )
            .map_err(|e| MonarrError::Database(format!("query ombi_staging_users: {e}")))?;
        let u_rows = u_stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, i64>(4)?,
                ))
            })
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        for r in u_rows {
            let row = r.map_err(|e| MonarrError::Database(e.to_string()))?;
            if row.3 != 0 || row.4 != 0 {
                return Err(MonarrError::Policy(format!(
                    "ombi staged user '{}' carries forbidden non-zero permissions/grants",
                    row.0
                )));
            }
            raw_users.push(row);
        }

        let mut uname_counts: HashMap<String, usize> = HashMap::new();
        let mut email_counts: HashMap<String, usize> = HashMap::new();
        for (_suid, uname, email, _, _) in &raw_users {
            *uname_counts
                .entry(uname.trim().to_ascii_lowercase())
                .or_insert(0) += 1;
            if let Some(em) = email.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                *email_counts.entry(em.to_ascii_lowercase()).or_insert(0) += 1;
            }
        }

        let mut unique_uname_to_suid: HashMap<String, String> = HashMap::new();
        let mut users = Vec::with_capacity(raw_users.len());
        for (suid, uname, email, _, _) in raw_users {
            let uname_norm = uname.trim().to_ascii_lowercase();
            let unique_uname = uname_counts.get(&uname_norm).copied().unwrap_or(0) == 1;
            let unique_email = match email.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                Some(em) => {
                    email_counts
                        .get(&em.to_ascii_lowercase())
                        .copied()
                        .unwrap_or(0)
                        == 1
                }
                None => false,
            };
            let resolved = unique_uname && unique_email;
            if unique_uname {
                unique_uname_to_suid.insert(uname_norm, suid.clone());
            }
            users.push(LegacySeerrUser {
                source_user_id: suid,
                username: uname.trim().to_string(),
                email,
                display_name: None,
                provider: None,
                server_instance: None,
                remote_user_id: None,
                role: UserRole::Viewer,
                allow_4k: false,
                movie_quota_limit: None,
                tv_quota_limit: None,
                resolved,
            });
        }

        let mut r_stmt = conn
            .prepare(
                "SELECT source_request_id, media_kind, external_id, title, season_number,
                        requested_by, status, decision, conflict_reason, approved_at, requested_at
                 FROM ombi_staging_requests
                 ORDER BY rowid ASC",
            )
            .map_err(|e| MonarrError::Database(format!("query ombi_staging_requests: {e}")))?;
        let r_rows = r_stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, Option<i32>>(4)?,
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, String>(6)?,
                    row.get::<_, String>(7)?,
                    row.get::<_, Option<String>>(8)?,
                    row.get::<_, Option<String>>(9)?,
                    row.get::<_, Option<String>>(10)?,
                ))
            })
            .map_err(|e| MonarrError::Database(e.to_string()))?;

        let now = Utc::now();
        let mut requests = Vec::new();
        for r in r_rows {
            let (
                src_rid,
                media_kind_raw,
                external_id,
                title,
                season_number,
                requested_by,
                _raw_status,
                decision_raw,
                conflict_reason,
                approved_at,
                requested_at,
            ) = r.map_err(|e| MonarrError::Database(e.to_string()))?;

            let kind = match media_kind_raw.trim().to_ascii_lowercase().as_str() {
                "movie" => MediaKind::Movie,
                "tv" => MediaKind::Tv,
                "music" => MediaKind::Music,
                other => {
                    return Err(MonarrError::Parse(format!(
                        "unsupported ombi media_kind '{other}' on request '{src_rid}'"
                    )));
                }
            };
            let decision_lc = decision_raw.trim().to_ascii_lowercase();
            let (status, approved_by, declined_reason) = match decision_lc.as_str() {
                "approved" => ("approved", Some("ombi-moderator".to_string()), None),
                "available" => ("available", Some("ombi-moderator".to_string()), None),
                "denied" => (
                    "declined",
                    None,
                    Some(
                        conflict_reason
                            .clone()
                            .filter(|s| !s.trim().is_empty())
                            .unwrap_or_else(|| "denied in Ombi".to_string()),
                    ),
                ),
                "conflict" => (
                    "declined",
                    None,
                    Some(
                        conflict_reason
                            .clone()
                            .filter(|s| !s.trim().is_empty())
                            .unwrap_or_else(|| "ombi moderation conflict".to_string()),
                    ),
                ),
                "pending" => ("pending", None, None),
                other => {
                    return Err(MonarrError::Parse(format!(
                        "unsupported ombi moderation decision '{other}' on request '{src_rid}'"
                    )));
                }
            };
            let req_by_clean = requested_by
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("ombi-unmapped")
                .to_string();
            let source_user_id = unique_uname_to_suid
                .get(&req_by_clean.to_ascii_lowercase())
                .cloned();
            let parsed_ext_num = external_id.trim().parse::<u64>().ok();
            let (tmdb_id, tvdb_id) = match kind {
                MediaKind::Tv => (None, parsed_ext_num),
                _ => (parsed_ext_num, None),
            };
            let created_at = requested_at
                .as_deref()
                .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                .map(|d| d.with_timezone(&Utc))
                .unwrap_or(now);
            let updated_at = approved_at
                .as_deref()
                .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                .map(|d| d.with_timezone(&Utc))
                .unwrap_or(created_at);
            requests.push(LegacySeerrRequest {
                source_request_id: src_rid,
                source_user_id,
                requested_by: req_by_clean,
                kind,
                title,
                year: None,
                tmdb_id,
                tvdb_id,
                external_id: Some(external_id),
                season_numbers: season_number.filter(|s| *s > 0).map(|s| vec![s]),
                seasons_available: Vec::new(),
                is_4k: false,
                status: status.to_string(),
                quality_profile: None,
                root_path: None,
                approved_by,
                declined_reason,
                note: conflict_reason,
                created_at,
                updated_at,
            });
        }

        Ok(LegacySeerrImportBatch {
            source: LegacySeerrSource::Ombi,
            source_instance: instance,
            users,
            requests,
        })
    }

    /// Preview an Ombi moderated import from a read-only `ombi_staging_*` SQLite snapshot.
    pub async fn preview_ombi_staged_db(
        &self,
        staged_db_path: &std::path::Path,
        source_instance: &str,
    ) -> Result<LegacySeerrImportReport> {
        let path = staged_db_path.to_path_buf();
        let inst = source_instance.to_string();
        let batch = tokio::task::spawn_blocking(move || Self::load_ombi_staged_batch(&path, &inst))
            .await
            .map_err(|e| MonarrError::Internal(e.to_string()))??;
        self.preview_legacy_seerr_import(&batch).await
    }

    /// Apply an Ombi moderated import from a read-only `ombi_staging_*` SQLite snapshot:
    /// zero implicit grants, unmapped principals mapped to disabled zero-grant `Viewer` accounts,
    /// zero auto-grabs, and idempotent replay.
    pub async fn apply_ombi_staged_db(
        &self,
        staged_db_path: &std::path::Path,
        source_instance: &str,
    ) -> Result<LegacySeerrImportReport> {
        let path = staged_db_path.to_path_buf();
        let inst = source_instance.to_string();
        let batch = tokio::task::spawn_blocking(move || Self::load_ombi_staged_batch(&path, &inst))
            .await
            .map_err(|e| MonarrError::Internal(e.to_string()))??;
        self.apply_legacy_seerr_import(&batch).await
    }

    /// Dry-run preview of a detached Overseerr or Jellyseerr import batch with zero DB writes.
    pub async fn preview_legacy_seerr_import(
        &self,
        batch: &LegacySeerrImportBatch,
    ) -> Result<LegacySeerrImportReport> {
        let source_instance = validate_instance(&batch.source_instance)?;
        let batch_clone = batch.clone();
        self.db
            .with_conn(move |conn| run_legacy_import_tx(conn, &batch_clone, &source_instance, true))
            .await
    }

    /// Idempotently apply a detached Overseerr or Jellyseerr import batch into Monarr's live
    /// tables, preserving pending vs fulfilled states and owner scopes while triggering zero grabs.
    pub async fn apply_legacy_seerr_import(
        &self,
        batch: &LegacySeerrImportBatch,
    ) -> Result<LegacySeerrImportReport> {
        let source_instance = validate_instance(&batch.source_instance)?;
        let batch_clone = batch.clone();
        self.db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let report = run_legacy_import_tx(&tx, &batch_clone, &source_instance, false)?;
                tx.commit()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(report)
            })
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ops::seerr::{
        AuthService, ProvisionRequestOutcome, RequestCatalogProvisioner, RequestListFilter,
    };
    use async_trait::async_trait;
    use chrono::Duration as ChronoDuration;
    use monarr_core::{EventBus, SecretVault};
    use monarr_db::Database;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tempfile::tempdir;

    struct CountingProvisioner(Arc<AtomicUsize>);

    #[async_trait]
    impl RequestCatalogProvisioner for CountingProvisioner {
        async fn provision_request(&self, _req: &MediaRequestRecord) -> Result<String> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok("unexpected-provision".into())
        }

        async fn provision_rich_request(
            &self,
            _req: &MediaRequestRecord,
            _override_exclusion: bool,
        ) -> Result<ProvisionRequestOutcome> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(ProvisionRequestOutcome {
                catalog_item_id: "unexpected-provision".into(),
                blocked_by_exclusion: false,
                message: None,
            })
        }
    }

    fn sample_batch(source: LegacySeerrSource, instance: &str) -> LegacySeerrImportBatch {
        let now = Utc::now();
        LegacySeerrImportBatch {
            source,
            source_instance: instance.to_string(),
            users: vec![
                LegacySeerrUser {
                    source_user_id: "u-1".into(),
                    username: "alice".into(),
                    display_name: Some("Alice".into()),
                    email: Some("alice@example.test".into()),
                    provider: Some(if source == LegacySeerrSource::Overseerr {
                        ExternalAuthProvider::Plex
                    } else {
                        ExternalAuthProvider::Jellyfin
                    }),
                    server_instance: Some(format!("{instance}-srv")),
                    remote_user_id: Some("remote-1".into()),
                    role: UserRole::Requester,
                    allow_4k: true,
                    movie_quota_limit: Some(5),
                    tv_quota_limit: Some(3),
                    resolved: true,
                },
                LegacySeerrUser {
                    source_user_id: "u-ambig".into(),
                    username: "ghost".into(),
                    display_name: None,
                    email: None,
                    provider: None,
                    server_instance: None,
                    remote_user_id: None,
                    role: UserRole::Admin,
                    allow_4k: true,
                    movie_quota_limit: None,
                    tv_quota_limit: None,
                    resolved: false,
                },
            ],
            requests: vec![
                LegacySeerrRequest {
                    source_request_id: "req-1".into(),
                    source_user_id: Some("u-1".into()),
                    requested_by: "alice".into(),
                    kind: MediaKind::Movie,
                    title: "Pending Film".into(),
                    year: Some(2025),
                    tmdb_id: Some(101),
                    tvdb_id: None,
                    external_id: None,
                    season_numbers: None,
                    seasons_available: Vec::new(),
                    is_4k: true,
                    status: "pending".into(),
                    quality_profile: Some("UHD-2160p".into()),
                    root_path: None,
                    approved_by: None,
                    declined_reason: None,
                    note: None,
                    created_at: now - ChronoDuration::days(2),
                    updated_at: now - ChronoDuration::days(2),
                },
                LegacySeerrRequest {
                    source_request_id: "req-2".into(),
                    source_user_id: Some("u-1".into()),
                    requested_by: "alice".into(),
                    kind: MediaKind::Movie,
                    title: "Fulfilled Film".into(),
                    year: Some(2024),
                    tmdb_id: Some(202),
                    tvdb_id: None,
                    external_id: None,
                    season_numbers: None,
                    seasons_available: Vec::new(),
                    is_4k: false,
                    status: "available".into(),
                    quality_profile: Some("HD-1080p".into()),
                    root_path: None,
                    approved_by: Some("mod-old".into()),
                    declined_reason: None,
                    note: None,
                    created_at: now - ChronoDuration::days(1),
                    updated_at: now - ChronoDuration::days(1),
                },
                LegacySeerrRequest {
                    source_request_id: "req-3".into(),
                    source_user_id: Some("u-1".into()),
                    requested_by: "alice".into(),
                    kind: MediaKind::Tv,
                    title: "Declined Show".into(),
                    year: Some(2023),
                    tmdb_id: Some(303),
                    tvdb_id: None,
                    external_id: None,
                    season_numbers: Some(vec![1, 3]),
                    seasons_available: Vec::new(),
                    is_4k: false,
                    status: "declined".into(),
                    quality_profile: None,
                    root_path: None,
                    approved_by: None,
                    declined_reason: Some("duplicate".into()),
                    note: None,
                    created_at: now - ChronoDuration::days(3),
                    updated_at: now - ChronoDuration::days(3),
                },
                LegacySeerrRequest {
                    source_request_id: "req-quarantined".into(),
                    source_user_id: Some("u-ambig".into()),
                    requested_by: "ghost".into(),
                    kind: MediaKind::Movie,
                    title: "Quarantined Film".into(),
                    year: Some(2025),
                    tmdb_id: Some(404),
                    tvdb_id: None,
                    external_id: None,
                    season_numbers: None,
                    seasons_available: Vec::new(),
                    is_4k: false,
                    status: "approved".into(),
                    quality_profile: None,
                    root_path: None,
                    approved_by: Some("legacy-admin".into()),
                    declined_reason: None,
                    note: None,
                    created_at: now,
                    updated_at: now,
                },
            ],
        }
    }

    #[tokio::test]
    async fn legacy_import_keeps_overlapping_login_names_separate_on_replay() {
        let db = Database::open_in_memory().unwrap();
        let engine = RequestsEngine::new(Default::default(), db.clone(), EventBus::default());
        let auth = AuthService::new(db, SecretVault::ephemeral());
        let owner = auth
            .create_user(
                serde_json::from_value(json!({
                    "username":"name@example.test","email":"alias@example.test"
                }))
                .unwrap(),
            )
            .await
            .unwrap();

        let mut batch = sample_batch(LegacySeerrSource::Overseerr, "legacy");
        batch.requests.clear();
        batch.users[0].username = "ALIAS@example.test".into();
        batch.users[0].email = Some("NAME@example.test".into());
        let preview = engine.preview_legacy_seerr_import(&batch).await.unwrap();
        assert_eq!(preview.users_created, 1);
        assert_eq!(auth.count_users().await.unwrap(), 1);
        let first = engine.apply_legacy_seerr_import(&batch).await.unwrap();
        assert_eq!(first.users_created, 1);
        let replay = engine.apply_legacy_seerr_import(&batch).await.unwrap();
        assert_eq!(replay.users_skipped_existing, 1);
        assert_eq!(auth.count_users().await.unwrap(), 2);
        let imported = auth
            .get_user_by_username("alias@example.test_1")
            .await
            .unwrap()
            .unwrap();
        assert_ne!(imported.id, owner.id);
        assert!(imported.email.is_none());
    }

    #[tokio::test]
    async fn p08c_overseerr_and_jellyseerr_dry_run_and_reimport_preserve_states_without_grabs() {
        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("legacy_import.db")).unwrap();
        let prov_calls = Arc::new(AtomicUsize::new(0));
        let engine = RequestsEngine::new(Default::default(), db.clone(), EventBus::default())
            .with_provisioner(Arc::new(CountingProvisioner(Arc::clone(&prov_calls))));
        let auth = AuthService::new(db.clone(), SecretVault::ephemeral());

        let overseerr = sample_batch(LegacySeerrSource::Overseerr, "ov-main");
        let jellyseerr = sample_batch(LegacySeerrSource::Jellyseerr, "js-home");

        // 1. Dry-run preview produces accurate counts and leaves DB completely untouched.
        let preview = engine
            .preview_legacy_seerr_import(&overseerr)
            .await
            .unwrap();
        assert!(preview.dry_run);
        assert_eq!(preview.users_created, 1);
        assert_eq!(preview.users_quarantined, vec!["u-ambig"]);
        assert_eq!(preview.requests_created, 3);
        assert_eq!(preview.requests_quarantined, vec!["req-quarantined"]);
        assert_eq!(preview.counts_by_status.get("pending"), Some(&1));
        assert_eq!(preview.counts_by_status.get("available"), Some(&1));
        assert_eq!(preview.counts_by_status.get("declined"), Some(&1));
        assert_eq!(auth.count_users().await.unwrap(), 0);
        assert!(engine.list_requests().await.unwrap().is_empty());

        // 2. First apply creates users & requests preserving pending vs available vs declined,
        //    quarantining unresolved identities with zero grants and zero provisioner grabs.
        let first = engine.apply_legacy_seerr_import(&overseerr).await.unwrap();
        assert!(!first.dry_run);
        assert_eq!(first.users_created, 1);
        assert_eq!(first.users_skipped_existing, 0);
        assert_eq!(first.users_quarantined, vec!["u-ambig"]);
        assert_eq!(first.requests_created, 3);
        assert_eq!(first.requests_skipped_existing, 0);
        assert_eq!(first.requests_quarantined, vec!["req-quarantined"]);
        assert_eq!(first.provision_calls_triggered, 0);
        assert_eq!(prov_calls.load(Ordering::SeqCst), 0);
        assert_eq!(auth.count_users().await.unwrap(), 1);
        assert_eq!(auth.count_admins().await.unwrap(), 0);

        // 3. Second apply of the exact same batch is 100% idempotent with identical per-state counts.
        let second = engine.apply_legacy_seerr_import(&overseerr).await.unwrap();
        assert_eq!(second.users_created, 0);
        assert_eq!(second.users_skipped_existing, 1);
        assert_eq!(second.requests_created, 0);
        assert_eq!(second.requests_skipped_existing, 3);
        assert_eq!(second.counts_by_status, first.counts_by_status);
        assert_eq!(prov_calls.load(Ordering::SeqCst), 0);

        // 4. Separate Jellyseerr import with overlapping usernames/source IDs stays distinct.
        let js_first = engine.apply_legacy_seerr_import(&jellyseerr).await.unwrap();
        assert_eq!(js_first.users_created, 1);
        assert_eq!(js_first.requests_created, 3);
        assert_eq!(auth.count_users().await.unwrap(), 2);

        let all_reqs = engine
            .list_requests_filtered(RequestListFilter::default())
            .await
            .unwrap();
        assert_eq!(all_reqs.len(), 6);
        assert_eq!(
            all_reqs
                .iter()
                .filter(|r| r.status == "pending" && r.is_4k)
                .count(),
            2
        );
        assert_eq!(
            all_reqs
                .iter()
                .filter(|r| r.status == "available" && !r.is_4k)
                .count(),
            2
        );
        assert_eq!(
            all_reqs
                .iter()
                .filter(
                    |r| r.status == "declined" && r.declined_reason.as_deref() == Some("duplicate")
                )
                .count(),
            2
        );
        // Zero grabs triggered across both Overseerr and Jellyseerr imports + replays.
        assert_eq!(prov_calls.load(Ordering::SeqCst), 0);

        // Verify no imported reservation was left in 'pending' provision state.
        let pending_prov: i64 = db
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM request_reservations WHERE provision = 'pending'",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
            .unwrap();
        assert_eq!(pending_prov, 0);
    }

    #[tokio::test]
    async fn p08c_ombi_moderated_import_enforces_zero_grants_preserves_decisions_quotas_and_no_auto_grabs(
    ) {
        let dir = tempdir().unwrap();
        let stage_path = dir.path().join("ombi_staging.db");
        {
            let stage_conn = Connection::open(&stage_path).unwrap();
            stage_conn
                .execute_batch(
                    "CREATE TABLE ombi_staging_users (
                        source_user_id TEXT PRIMARY KEY,
                        username TEXT NOT NULL,
                        email TEXT,
                        permissions INTEGER NOT NULL,
                        grants_count INTEGER NOT NULL
                     );
                     CREATE TABLE ombi_staging_requests (
                        source_request_id TEXT PRIMARY KEY,
                        media_kind TEXT NOT NULL,
                        external_id TEXT NOT NULL,
                        title TEXT NOT NULL,
                        season_number INTEGER,
                        requested_by TEXT,
                        status TEXT NOT NULL,
                        decision TEXT NOT NULL,
                        conflict_reason TEXT,
                        approved_at TEXT,
                        requested_at TEXT
                     );",
                )
                .unwrap();
            stage_conn
                .execute(
                    "INSERT INTO ombi_staging_users VALUES
                     ('om-u1', 'ombi-alice', 'ombi-alice@example.test', 0, 0),
                     ('om-unmapped', 'ombi-ghost', NULL, 0, 0)",
                    [],
                )
                .unwrap();
            stage_conn
                .execute(
                    "INSERT INTO ombi_staging_requests VALUES
                     ('om-r1', 'movie', '901', 'Approved Ombi Film', NULL, 'ombi-alice', 'approved', 'approved', NULL, '2026-12-01T01:00:00Z', '2026-12-01T00:00:00Z'),
                     ('om-r2', 'tv', '902', 'Conflicted Ombi Show', 2, 'ombi-ghost', 'denied', 'conflict', 'duplicate quality rule', NULL, '2026-12-02T00:00:00Z'),
                     ('om-r3', 'movie', '903', 'Pending Unattributed Film', NULL, NULL, 'pending', 'pending', NULL, NULL, '2026-12-03T00:00:00Z'),
                     ('om-music', 'music', '904', 'Unsupported Ombi Album', NULL, 'ombi-alice', 'pending', 'pending', NULL, NULL, '2026-12-04T00:00:00Z')",
                    [],
                )
                .unwrap();
        }

        let db = Database::open(&dir.path().join("monarr_ombi_import.db")).unwrap();
        let prov_calls = Arc::new(AtomicUsize::new(0));
        let engine = RequestsEngine::new(Default::default(), db.clone(), EventBus::default())
            .with_provisioner(Arc::new(CountingProvisioner(Arc::clone(&prov_calls))));

        // Dry-run preview leaves local DB untouched.
        let preview = engine
            .preview_ombi_staged_db(&stage_path, "ombi-home")
            .await
            .unwrap();
        assert!(preview.dry_run);
        assert_eq!(preview.users_created, 2);
        assert_eq!(preview.users_quarantined, vec!["om-unmapped".to_string()]);
        assert_eq!(preview.requests_created, 3);
        assert_eq!(preview.requests_quarantined, vec!["om-music".to_string()]);
        assert_eq!(prov_calls.load(Ordering::SeqCst), 0);
        assert!(engine.list_requests().await.unwrap().is_empty());

        // Apply staged DB import: preserves moderated states/actors, zero grants, zero auto-grabs.
        let applied = engine
            .apply_ombi_staged_db(&stage_path, "ombi-home")
            .await
            .unwrap();
        assert!(!applied.dry_run);
        assert_eq!(applied.requests_created, 3);
        assert_eq!(applied.requests_quarantined, vec!["om-music".to_string()]);
        assert_eq!(applied.provision_calls_triggered, 0);
        assert_eq!(prov_calls.load(Ordering::SeqCst), 0);

        // Idempotent replay creates zero duplicate rows and triggers zero grabs.
        let replay = engine
            .apply_ombi_staged_db(&stage_path, "ombi-home")
            .await
            .unwrap();
        assert_eq!(replay.users_created, 0);
        assert_eq!(replay.users_skipped_existing, 2);
        assert_eq!(replay.requests_created, 0);
        assert_eq!(replay.requests_skipped_existing, 3);
        assert_eq!(prov_calls.load(Ordering::SeqCst), 0);

        // Verify zero implicit grants and unmapped principal stays disabled zero-grant Viewer.
        let auth = AuthService::new(db.clone(), SecretVault::ephemeral());
        let alice = auth
            .get_user_by_username("ombi-alice")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(alice.role, UserRole::Viewer);
        assert_eq!(alice.permissions, PermissionFlags::NONE);
        assert!(alice.enabled);

        let ghost = auth
            .get_user_by_username("ombi-ghost")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ghost.role, UserRole::Viewer);
        assert_eq!(ghost.permissions, PermissionFlags::NONE);
        assert!(
            !ghost.enabled,
            "unmapped Ombi principal must remain disabled"
        );
        assert!(ghost.email.is_none());

        let imported = engine.list_requests().await.unwrap();
        assert_eq!(imported.len(), 3);
        let r1 = imported
            .iter()
            .find(|r| r.title == "Approved Ombi Film")
            .unwrap();
        assert_eq!(r1.status, "approved");
        assert_eq!(r1.approved_by.as_deref(), Some("ombi-moderator"));
        let r2 = imported
            .iter()
            .find(|r| r.title == "Conflicted Ombi Show")
            .unwrap();
        assert_eq!(r2.status, "declined");
        assert_eq!(
            r2.declined_reason.as_deref(),
            Some("duplicate quality rule")
        );
        assert_eq!(r2.user_id.as_deref(), Some(ghost.id.as_str()));

        // Direct batch also preserves quota caps while enforcing Viewer zero-grant + rejecting elevated grants.
        let elevated = LegacySeerrImportBatch {
            source: LegacySeerrSource::Ombi,
            source_instance: "ombi-home".into(),
            users: vec![LegacySeerrUser {
                source_user_id: "om-admin".into(),
                username: "ombi-admin-attempt".into(),
                email: None,
                display_name: None,
                provider: None,
                server_instance: None,
                remote_user_id: None,
                role: UserRole::Admin,
                allow_4k: false,
                movie_quota_limit: Some(5),
                tv_quota_limit: Some(3),
                resolved: true,
            }],
            requests: Vec::new(),
        };
        assert!(engine.apply_legacy_seerr_import(&elevated).await.is_err());

        let quota_batch = LegacySeerrImportBatch {
            source: LegacySeerrSource::Ombi,
            source_instance: "ombi-quota".into(),
            users: vec![LegacySeerrUser {
                source_user_id: "om-q1".into(),
                username: "ombi-quota-user".into(),
                email: Some("ombi-q1@example.test".into()),
                display_name: None,
                provider: None,
                server_instance: None,
                remote_user_id: None,
                role: UserRole::Viewer,
                allow_4k: false,
                movie_quota_limit: Some(4),
                tv_quota_limit: Some(2),
                resolved: true,
            }],
            requests: Vec::new(),
        };
        engine
            .apply_legacy_seerr_import(&quota_batch)
            .await
            .unwrap();
        let qu = auth
            .get_user_by_username("ombi-quota-user")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(qu.role, UserRole::Viewer);
        assert_eq!(qu.permissions, PermissionFlags::NONE);
        assert_eq!(qu.movie_quota_limit, Some(4));
        assert_eq!(qu.tv_quota_limit, Some(2));

        // Fail closed if staged SQLite carries non-zero grants_count / permissions.
        let bad_stage_path = dir.path().join("ombi_bad_staging.db");
        {
            let bad_conn = Connection::open(&bad_stage_path).unwrap();
            bad_conn
                .execute_batch(
                    "CREATE TABLE ombi_staging_users (source_user_id TEXT, username TEXT, email TEXT, permissions INTEGER, grants_count INTEGER);
                     CREATE TABLE ombi_staging_requests (source_request_id TEXT, media_kind TEXT, external_id TEXT, title TEXT, season_number INTEGER, requested_by TEXT, status TEXT, decision TEXT, conflict_reason TEXT, approved_at TEXT, requested_at TEXT);
                     INSERT INTO ombi_staging_users VALUES ('u1', 'bad', NULL, 8, 1);",
                )
                .unwrap();
        }
        assert!(engine
            .apply_ombi_staged_db(&bad_stage_path, "ombi-bad")
            .await
            .is_err());
    }

    #[tokio::test]
    async fn as63_dry_run_dedups_intra_batch_and_ombi_tv_uses_tvdb_id() {
        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("as63.db")).unwrap();
        let engine = RequestsEngine::new(Default::default(), db.clone(), EventBus::default());
        let now = Utc::now();
        let dup_batch = LegacySeerrImportBatch {
            source: LegacySeerrSource::Overseerr,
            source_instance: "ov-dup".into(),
            users: vec![LegacySeerrUser {
                source_user_id: "u1".into(),
                username: "dup_user".into(),
                email: None,
                display_name: None,
                role: UserRole::Requester,
                provider: None,
                server_instance: None,
                remote_user_id: None,
                allow_4k: false,
                resolved: true,
                movie_quota_limit: None,
                tv_quota_limit: None,
            }],
            requests: vec![
                LegacySeerrRequest {
                    source_request_id: "r1".into(),
                    source_user_id: Some("u1".into()),
                    requested_by: "dup_user".into(),
                    kind: MediaKind::Movie,
                    title: "Dup Movie".into(),
                    year: Some(2025),
                    tmdb_id: Some(123),
                    tvdb_id: None,
                    external_id: Some("tmdb:123".into()),
                    season_numbers: None,
                    seasons_available: vec![],
                    is_4k: false,
                    status: "pending".into(),
                    quality_profile: None,
                    root_path: None,
                    approved_by: None,
                    declined_reason: None,
                    note: None,
                    created_at: now,
                    updated_at: now,
                },
                LegacySeerrRequest {
                    source_request_id: "r1".into(),
                    source_user_id: Some("u1".into()),
                    requested_by: "dup_user".into(),
                    kind: MediaKind::Movie,
                    title: "Dup Movie".into(),
                    year: Some(2025),
                    tmdb_id: Some(123),
                    tvdb_id: None,
                    external_id: Some("tmdb:123".into()),
                    season_numbers: None,
                    seasons_available: vec![],
                    is_4k: false,
                    status: "pending".into(),
                    quality_profile: None,
                    root_path: None,
                    approved_by: None,
                    declined_reason: None,
                    note: None,
                    created_at: now,
                    updated_at: now,
                },
            ],
        };
        let dry = engine
            .preview_legacy_seerr_import(&dup_batch)
            .await
            .unwrap();
        let applied = engine.apply_legacy_seerr_import(&dup_batch).await.unwrap();
        assert_eq!(dry.requests_created, 1);
        assert_eq!(dry.requests_skipped_existing, 1);
        assert_eq!(dry.requests_created, applied.requests_created);
        assert_eq!(
            dry.requests_skipped_existing,
            applied.requests_skipped_existing
        );

        let stage_path = dir.path().join("ombi_tv_stage.db");
        {
            let conn = Connection::open(&stage_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE ombi_staging_users (source_user_id TEXT, username TEXT, email TEXT, permissions INTEGER, grants_count INTEGER);
                 CREATE TABLE ombi_staging_requests (source_request_id TEXT, media_kind TEXT, external_id TEXT, title TEXT, season_number INTEGER, requested_by TEXT, status TEXT, decision TEXT, conflict_reason TEXT, approved_at TEXT, requested_at TEXT);
                 INSERT INTO ombi_staging_requests VALUES ('tv-1', 'tv', '81189', 'Breaking Bad', 1, 'alice', 'approved', 'pending', NULL, NULL, NULL);",
            )
            .unwrap();
        }
        let batch = RequestsEngine::load_ombi_staged_batch(&stage_path, "ombi-tv").unwrap();
        assert_eq!(batch.requests.len(), 1);
        assert_eq!(batch.requests[0].tvdb_id, Some(81189));
        assert_eq!(batch.requests[0].tmdb_id, None);
    }
}
