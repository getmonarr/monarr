//! Extended Seerr v1 compatibility endpoints: request PUT/retry, issueComment
//! ownership CRUD, zero-oracle password reset & Plex auth, RBAC-enforced user
//! settings, watchlist, media, overrideRule, blocklist, and catalog-backed discovery.
//!
//! All state is durably persisted through `ControlPlane` into native SQLite
//! (`RequestsEngine` / `AuthService` / `IssuesService` / `kv_settings`). Zero
//! in-memory or router-scoped mutable stores exist in this module.

use super::v1_routes::{project_seerr_user, seerr_err_response};
use super::{
    effective_web_config, load_validated_seerr_request_entries, parse_canonical_numeric_request_id,
    parse_positive_u64, reject_unexpected_query_params, require_seerr_decision_admin,
    resolve_global_target_entry, run_discover_list, validate_request_id, DiscoverPageQuery,
    RequestTargetId, SeerrRequestReadScope,
};
use crate::auth::{
    build_clear_session_cookie_header, build_session_cookie_header, check_auth_ip_rate_limit,
    extract_bearer_token, extract_session_cookie, is_own_account, is_request_secure_for_cfg,
    resolve_request_client_ip, stamp_actor_is_admin, AuthIpLimiter, AuthPrincipal,
};
use crate::{json_err, parse_optional_json_body, EffectiveWebConfig, WebAppState};
use axum::body::Bytes;
use axum::extract::{ConnectInfo, Extension, Path as AxumPath, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use monarr_core::config::WebConfig;
use monarr_core::{MediaKind, MonarrError, SecretString};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::Arc;

const PERM_MANAGE_USERS_BIT: u64 = 1 << 6;
pub(super) const PERM_MANAGE_REQUESTS_BIT: u64 = 1 << 5;
pub(super) const PERM_MANAGE_ISSUES_BIT: u64 = 1 << 4;
const PERM_REQUEST_4K_BIT: u64 = 1 << 1;
const PERM_ADMIN_BIT: u64 = 1 << 7;
const PERM_AUTO_APPROVE_BIT: u64 = 1 << 2;
const PERM_AUTO_APPROVE_4K_BIT: u64 = 1 << 3;
/// Default grants of the `manager` role (request, 4K, auto-approve, issues, requests, playback).
const MANAGER_ROLE_BITS: u64 = 0x13f;

pub(super) fn is_safe_session_cookie_token(tok: &str) -> bool {
    !tok.is_empty()
        && tok.len() <= 512
        && tok
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn sha256_hex_parts(parts: &[&str]) -> String {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update((part.len() as u64).to_be_bytes());
        hasher.update(part.as_bytes());
    }
    let digest = hasher.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

fn principal_permission_bits(p: &AuthPrincipal) -> u64 {
    p.raw_user
        .as_ref()
        .and_then(|u| u.get("permissions"))
        .and_then(Value::as_u64)
        .unwrap_or(0)
}

pub(super) fn is_privileged_session(p: &AuthPrincipal, required_bit: u64) -> bool {
    if p.kind != "session" {
        return false;
    }
    let bits = principal_permission_bits(p);
    p.is_admin
        || p.role.eq_ignore_ascii_case("admin")
        || (bits & PERM_ADMIN_BIT) != 0
        || (bits & required_bit) != 0
}

pub(super) fn is_privileged_actor(
    eff_cfg: &WebConfig,
    principal: Option<&AuthPrincipal>,
    headers: &HeaderMap,
    required_bit: u64,
) -> bool {
    if require_seerr_decision_admin(eff_cfg, principal, headers).is_ok() {
        return true;
    }
    principal.is_some_and(|p| is_privileged_session(p, required_bit))
}

/// Resolve either a native string user UUID or a numeric Seerr `compat_id`
/// (emitted by `GET /seerr/api/v1/auth/me`) into the canonical native user ID.
///
/// Non-privileged session callers can only resolve their own `compat_id`; any
/// other numeric ID returns `403 Forbidden` without enumerating users.
pub(super) async fn resolve_seerr_user_id(
    st: &WebAppState,
    eff_cfg: &WebConfig,
    principal: Option<&AuthPrincipal>,
    headers: &HeaderMap,
    raw_user_id: &str,
) -> std::result::Result<String, Response> {
    let validated = validate_request_id(raw_user_id)?;
    if !validated.bytes().all(|b| b.is_ascii_digit()) {
        return Ok(validated.to_string());
    }
    let num_id = parse_canonical_numeric_request_id(validated)?;
    let is_priv = is_privileged_actor(eff_cfg, principal, headers, PERM_MANAGE_USERS_BIT);
    if let Some(p) = principal.filter(|p| p.kind == "session") {
        if let Some(uid) = p
            .user_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            match st.control.seerr_compat_user_id(uid).await {
                Ok(mapped) if mapped == num_id => return Ok(uid.to_string()),
                Ok(_) if !is_priv => {
                    return Err(json_err(
                        StatusCode::FORBIDDEN,
                        "forbidden: cannot access another user's settings",
                    ));
                }
                Err(e) if !is_priv => return Err(seerr_err_response(&e)),
                _ => {}
            }
        } else if !is_priv {
            return Err(json_err(
                StatusCode::UNAUTHORIZED,
                "unauthorized: missing verified user identity",
            ));
        }
    }
    if !is_priv {
        return Err(json_err(
            StatusCode::FORBIDDEN,
            "forbidden: authenticated session or admin required",
        ));
    }
    let raw = st
        .control
        .seerr_list_users()
        .await
        .map_err(|e| seerr_err_response(&e))?;
    for user in super::v1_routes::extract_users_vec(raw) {
        let Some(uid) = user
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        if user.get("compat_id").and_then(Value::as_u64) == Some(num_id) {
            return Ok(uid.to_string());
        }
        if st.control.seerr_compat_user_id(uid).await.ok() == Some(num_id) {
            return Ok(uid.to_string());
        }
    }
    Err(json_err(StatusCode::NOT_FOUND, "user not found"))
}

fn map_policy_error_status(e: &MonarrError) -> Response {
    if let MonarrError::Policy(msg) = e {
        let lower = msg.to_ascii_lowercase();
        if lower.contains("forbidden")
            || lower.contains("belongs to another")
            || lower.contains("only the comment author")
            || lower.contains("only the request owner")
            || lower.contains("4k requests are not enabled")
            || lower.contains("requires manager")
            || lower.contains("requires manage_users")
        {
            return json_err(
                StatusCode::FORBIDDEN,
                super::v1_routes::redact_seerr_error_text(msg),
            );
        }
        if lower.contains("cannot be edited")
            || lower.contains("cannot be retried")
            || lower.contains("only failed requests")
            || lower.contains("changed since review")
            || lower.contains("ambiguous media target")
            || lower.contains("identity changed")
            || lower.contains("ownership changed")
            || lower.contains("already linked")
            || lower.contains("multiple linked accounts")
        {
            return json_err(
                StatusCode::CONFLICT,
                super::v1_routes::redact_seerr_error_text(msg),
            );
        }
    }
    seerr_err_response(e)
}

/// What a route does to the user it names. Every user-scoped route has to pick one, so the
/// admin-target rule in [`resolve_user_scope_actor`] cannot be left out by accident.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum UserScope {
    /// Read the user's data: the user, a MANAGE_USERS holder or a full admin.
    Read,
    /// Change the user's data: the user, a full admin, or MANAGE_USERS on a non-admin.
    Write,
    /// Like `Write`, but never as self-service: the caller must hold MANAGE_USERS.
    Manage,
    /// Attach or detach a login identity: the user or a full admin only.
    LinkedAccount,
}

#[derive(Debug, Clone, PartialEq)]
pub(super) enum UserScopeActor {
    /// Full admin: admin token, admin role or the ADMIN permission bit.
    Admin,
    /// MANAGE_USERS holder without full admin rights. `target` is the stored row of the user
    /// being changed (`Null` for reads).
    Manager {
        permissions: u64,
        target: Value,
    },
    SelfUser(String),
}

impl UserScopeActor {
    pub(super) fn is_privileged(&self) -> bool {
        !matches!(self, Self::SelfUser(_))
    }

    /// A MANAGE_USERS holder may hand out only permissions they hold, and never admin.
    /// Permissions the target already has may be sent back unchanged.
    pub(super) fn check_grants(&self, body: &Value) -> std::result::Result<(), Response> {
        let Self::Manager {
            permissions,
            target,
        } = self
        else {
            return Ok(());
        };
        let mut granted = body.get("permissions").and_then(Value::as_u64).unwrap_or(0);
        if let Some(role) = body.get("role").and_then(Value::as_str) {
            match role.trim().to_ascii_lowercase().as_str() {
                "admin" => granted |= PERM_ADMIN_BIT,
                "manager" => granted |= MANAGER_ROLE_BITS,
                _ => {}
            }
        }
        for (camel, snake, bits) in [
            (
                "autoApproveMovies",
                "auto_approve_movies",
                PERM_AUTO_APPROVE_BIT,
            ),
            ("autoApproveTv", "auto_approve_tv", PERM_AUTO_APPROVE_BIT),
            (
                "autoApprove4k",
                "auto_approve_4k",
                PERM_AUTO_APPROVE_4K_BIT | PERM_REQUEST_4K_BIT,
            ),
            ("allow4kRequests", "allow_4k_requests", PERM_REQUEST_4K_BIT),
        ] {
            let requested = [camel, snake]
                .iter()
                .any(|k| body.get(*k).and_then(Value::as_bool) == Some(true));
            if requested && target.get(snake).and_then(Value::as_bool) != Some(true) {
                granted |= bits;
            }
        }
        let held = target
            .get("permissions")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        if granted & !held & (!permissions | PERM_ADMIN_BIT) != 0 {
            return Err(json_err(
                StatusCode::FORBIDDEN,
                "forbidden: cannot grant permissions you do not hold",
            ));
        }
        Ok(())
    }
}

fn user_row_is_admin(row: &Value) -> bool {
    row.get("role")
        .and_then(Value::as_str)
        .is_some_and(|r| r.trim().eq_ignore_ascii_case("admin"))
        || row
            .get("permissions")
            .and_then(Value::as_u64)
            .is_some_and(|bits| (bits & PERM_ADMIN_BIT) != 0)
        || ["is_admin", "isAdmin"]
            .iter()
            .any(|k| row.get(*k).and_then(Value::as_bool) == Some(true))
}

fn require_user_manager(
    eff_cfg: &WebConfig,
    principal: Option<&AuthPrincipal>,
    headers: &HeaderMap,
) -> std::result::Result<(), Response> {
    if is_privileged_actor(eff_cfg, principal, headers, PERM_MANAGE_USERS_BIT) {
        return Ok(());
    }
    Err(json_err(
        StatusCode::FORBIDDEN,
        "forbidden: MANAGE_USERS or admin permission required",
    ))
}

pub(super) async fn resolve_user_scope_actor(
    st: &WebAppState,
    eff_cfg: &WebConfig,
    principal: Option<&AuthPrincipal>,
    headers: &HeaderMap,
    target_user_id: &str,
    scope: UserScope,
) -> std::result::Result<UserScopeActor, Response> {
    if is_privileged_actor(eff_cfg, principal, headers, PERM_ADMIN_BIT) {
        return Ok(UserScopeActor::Admin);
    }
    // Linking a login identity is taking the account over, so MANAGE_USERS is not enough.
    if scope != UserScope::LinkedAccount
        && is_privileged_actor(eff_cfg, principal, headers, PERM_MANAGE_USERS_BIT)
    {
        let permissions = principal.map_or(0, principal_permission_bits);
        if scope == UserScope::Read {
            return Ok(UserScopeActor::Manager {
                permissions,
                target: Value::Null,
            });
        }
        let raw = st
            .control
            .seerr_list_users()
            .await
            .map_err(|e| seerr_err_response(&e))?;
        let Some(target) = super::v1_routes::extract_users_vec(raw)
            .into_iter()
            .find(|u| u.get("id").and_then(Value::as_str) == Some(target_user_id))
        else {
            return Err(json_err(StatusCode::NOT_FOUND, "user not found"));
        };
        if user_row_is_admin(&target) {
            return Err(json_err(
                StatusCode::FORBIDDEN,
                "forbidden: only an admin may change an admin account",
            ));
        }
        return Ok(UserScopeActor::Manager {
            permissions,
            target,
        });
    }
    if scope == UserScope::Manage {
        return Err(json_err(
            StatusCode::FORBIDDEN,
            "forbidden: MANAGE_USERS or admin permission required",
        ));
    }
    let Some(p) = principal else {
        return Err(json_err(
            StatusCode::FORBIDDEN,
            "forbidden: authenticated session or admin required",
        ));
    };
    if p.kind != "session" {
        return Err(json_err(
            StatusCode::FORBIDDEN,
            "forbidden: cannot access another user's settings",
        ));
    }
    let Some(uid) = p
        .user_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Err(json_err(
            StatusCode::UNAUTHORIZED,
            "unauthorized: missing verified user identity",
        ));
    };
    if uid != target_user_id {
        return Err(json_err(
            StatusCode::FORBIDDEN,
            "forbidden: cannot access another user's settings",
        ));
    }
    Ok(UserScopeActor::SelfUser(uid.to_string()))
}

/// The one way this module writes user settings: it tells the control layer whether the caller
/// is a full admin, which the control layer needs to protect admin accounts itself.
async fn update_user_settings(
    st: &WebAppState,
    actor: &UserScopeActor,
    target: &str,
    section: &str,
    mut body: Value,
) -> monarr_core::Result<Value> {
    stamp_actor_is_admin(&mut body, matches!(actor, UserScopeActor::Admin));
    st.control
        .seerr_user_settings_update(target, section, body, actor.is_privileged())
        .await
}

fn validate_safe_root_folder(raw: &str) -> std::result::Result<String, Response> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 512
        || trimmed.chars().any(char::is_control)
        || trimmed.split(['/', '\\']).any(|seg| seg == "..")
    {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "invalid 'rootFolder' path override",
        ));
    }
    Ok(trimmed.to_string())
}

fn validate_optional_tags(val: Option<&Value>) -> std::result::Result<Option<Vec<i64>>, Response> {
    let Some(v) = val else {
        return Ok(None);
    };
    if v.is_null() {
        return Ok(None);
    }
    let Some(arr) = v.as_array() else {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "invalid 'tags' field; expected array of positive integers",
        ));
    };
    if arr.len() > 64 {
        return Err(json_err(StatusCode::BAD_REQUEST, "too many tags (max 64)"));
    }
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(id) = item.as_i64().filter(|&n| n > 0) else {
            return Err(json_err(
                StatusCode::BAD_REQUEST,
                "tags must contain only positive integers",
            ));
        };
        out.push(id);
    }
    Ok(Some(out))
}

fn validate_optional_seasons(
    val: Option<&Value>,
) -> std::result::Result<Option<Vec<i64>>, Response> {
    let Some(v) = val else {
        return Ok(None);
    };
    if v.is_null() {
        return Ok(None);
    }
    let Some(arr) = v.as_array() else {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "invalid 'seasons' field; expected array of positive integers",
        ));
    };
    if arr.len() > 100 {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "too many seasons specified",
        ));
    }
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(sn) = item.as_i64().filter(|&n| n > 0) else {
            return Err(json_err(
                StatusCode::BAD_REQUEST,
                "seasons must contain positive integers",
            ));
        };
        out.push(sn);
    }
    out.sort_unstable();
    out.dedup();
    Ok(Some(out))
}

// =========================================================================
// 1. Request PUT (edit before fulfillment) & POST /retry
// =========================================================================

pub(super) async fn seerr_request_update(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    principal_ext: Option<Extension<Option<AuthPrincipal>>>,
    headers: HeaderMap,
    AxumPath(request_id): AxumPath<String>,
    Query(raw_params): Query<BTreeMap<String, String>>,
    Json(body): Json<Value>,
) -> Response {
    let eff_cfg = effective_web_config(&st, eff_cfg_ext.as_ref());
    if !eff_cfg.enable_seerr_compat {
        return StatusCode::NOT_FOUND.into_response();
    }
    if let Err(resp) = reject_unexpected_query_params(&raw_params, &["apikey"]) {
        return resp;
    }
    let Some(obj) = body.as_object() else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "request body must be a JSON object",
        );
    };

    let principal = principal_ext.as_ref().and_then(|Extension(p)| p.as_ref());
    let privileged = is_privileged_actor(eff_cfg, principal, &headers, PERM_MANAGE_REQUESTS_BIT);
    let session_uid = principal
        .filter(|p| p.kind == "session")
        .and_then(|p| p.user_id.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty());

    if !privileged && session_uid.is_none() {
        return json_err(
            StatusCode::FORBIDDEN,
            "forbidden: admin, manager, or request owner session required",
        );
    }

    let target_id = if eff_cfg.seerr_compat_numeric_ids && privileged {
        RequestTargetId::Numeric(match parse_canonical_numeric_request_id(&request_id) {
            Ok(id) => id,
            Err(resp) => return resp,
        })
    } else {
        RequestTargetId::Native(match validate_request_id(&request_id) {
            Ok(id) => id.to_string(),
            Err(resp) => return resp,
        })
    };

    let (native_id, existing) = if privileged {
        match resolve_global_target_entry(&st, &target_id).await {
            Ok(Some(found)) => found,
            Ok(None) => return json_err(StatusCode::NOT_FOUND, "request not found"),
            Err(resp) => return resp,
        }
    } else {
        let uid = session_uid.unwrap();
        let entries = match load_validated_seerr_request_entries(
            &st,
            SeerrRequestReadScope::UserSession(uid),
        )
        .await
        {
            Ok(e) => e,
            Err(resp) => return resp,
        };
        let target_native = match &target_id {
            RequestTargetId::Native(s) => s.as_str(),
            RequestTargetId::Numeric(_) => {
                return json_err(StatusCode::FORBIDDEN, "forbidden: invalid session target");
            }
        };
        match entries.into_iter().find(|e| e.id == target_native) {
            Some(e) => (e.id, e.value),
            None => {
                return json_err(
                    StatusCode::FORBIDDEN,
                    "forbidden: cannot edit another user's or missing request",
                );
            }
        }
    };

    let req_status = existing["status"].as_i64().unwrap_or(0);
    let media_status = existing["media"]["status"].as_i64().unwrap_or(0);
    if media_status == 5 || req_status == 3 || req_status != 1 {
        if !privileged && req_status != 1 && media_status != 5 && req_status != 3 {
            return json_err(
                StatusCode::FORBIDDEN,
                "forbidden: only pending requests can be edited by requester",
            );
        }
        return json_err(
            StatusCode::CONFLICT,
            "cannot edit a fulfilled, approved, or declined request",
        );
    }

    let seasons = match validate_optional_seasons(obj.get("seasons")) {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    if seasons.is_some() && existing["type"].as_str() != Some("tv") {
        return json_err(
            StatusCode::BAD_REQUEST,
            "seasons can only be edited on TV requests",
        );
    }
    let profile_id = match obj.get("profileId") {
        None | Some(Value::Null) => None,
        Some(v) => {
            if !privileged {
                return json_err(
                    StatusCode::FORBIDDEN,
                    "forbidden: profileId override requires manager or admin permission",
                );
            }
            match v.as_i64().filter(|&n| n > 0) {
                Some(n) => Some(n),
                None => {
                    return json_err(
                        StatusCode::BAD_REQUEST,
                        "invalid 'profileId'; expected positive integer",
                    );
                }
            }
        }
    };
    let quality_profile = match obj
        .get("qualityProfile")
        .or_else(|| obj.get("quality_profile"))
    {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => {
            if !privileged {
                return json_err(
                    StatusCode::FORBIDDEN,
                    "forbidden: qualityProfile override requires manager or admin permission",
                );
            }
            let t = s.trim();
            if t.is_empty() || t.len() > 128 || t.chars().any(char::is_control) {
                return json_err(StatusCode::BAD_REQUEST, "invalid 'qualityProfile'");
            }
            Some(t.to_string())
        }
        Some(_) => {
            return json_err(
                StatusCode::BAD_REQUEST,
                "invalid 'qualityProfile'; expected string",
            );
        }
    };
    let root_folder = match obj.get("rootFolder") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => {
            if !privileged {
                return json_err(
                    StatusCode::FORBIDDEN,
                    "forbidden: rootFolder override requires manager or admin permission",
                );
            }
            match validate_safe_root_folder(s) {
                Ok(rf) => Some(rf),
                Err(resp) => return resp,
            }
        }
        Some(_) => {
            return json_err(
                StatusCode::BAD_REQUEST,
                "invalid 'rootFolder'; expected string",
            );
        }
    };
    let server_id = match obj.get("serverId") {
        None | Some(Value::Null) => None,
        Some(v) => {
            if !privileged {
                return json_err(
                    StatusCode::FORBIDDEN,
                    "forbidden: serverId override requires manager or admin permission",
                );
            }
            match v.as_i64().filter(|&n| n >= 0) {
                Some(n) => Some(n),
                None => {
                    return json_err(
                        StatusCode::BAD_REQUEST,
                        "invalid 'serverId'; expected non-negative integer",
                    );
                }
            }
        }
    };
    let tags = match validate_optional_tags(obj.get("tags")) {
        Ok(t) => t,
        Err(resp) => return resp,
    };
    if tags.is_some() && !privileged {
        return json_err(
            StatusCode::FORBIDDEN,
            "forbidden: tags override requires manager or admin permission",
        );
    }
    let is_4k = match obj.get("is4k").or_else(|| obj.get("is_4k")) {
        None | Some(Value::Null) => None,
        Some(Value::Bool(b)) => {
            if *b && !privileged {
                let can_4k = principal.is_some_and(|p| {
                    (principal_permission_bits(p) & PERM_REQUEST_4K_BIT) != 0
                        || p.raw_user
                            .as_ref()
                            .and_then(|u| u.get("allow_4k_requests"))
                            .and_then(Value::as_bool)
                            .unwrap_or(false)
                });
                if !can_4k {
                    return json_err(
                        StatusCode::FORBIDDEN,
                        "forbidden: 4K requests are not enabled for this account",
                    );
                }
            }
            Some(*b)
        }
        Some(_) => {
            return json_err(StatusCode::BAD_REQUEST, "invalid 'is4k'; expected boolean");
        }
    };

    let mut patch = serde_json::Map::new();
    patch.insert("is_privileged_editor".into(), json!(privileged));
    if let Some(uid) = session_uid {
        patch.insert("editor_user_id".into(), json!(uid));
    }
    if let Some(sn) = seasons {
        patch.insert("seasons".into(), json!(sn));
    }
    if let Some(pid) = profile_id {
        patch.insert("profileId".into(), json!(pid));
    }
    if let Some(qp) = quality_profile {
        patch.insert("qualityProfile".into(), json!(qp));
    }
    if let Some(rf) = root_folder {
        patch.insert("rootFolder".into(), json!(rf));
    }
    if let Some(sid) = server_id {
        patch.insert("serverId".into(), json!(sid));
    }
    if let Some(t) = tags {
        patch.insert("tags".into(), json!(t));
    }
    if let Some(k4) = is_4k {
        patch.insert("is4k".into(), json!(k4));
    }
    if let Some(note) = obj.get("note").and_then(Value::as_str) {
        patch.insert("note".into(), json!(note));
    }

    match st
        .control
        .seerr_edit_request(&native_id, Value::Object(patch))
        .await
    {
        Ok(v) => match super::seerr_request_from_record(&v) {
            Ok(Some(mut mapped)) => {
                if eff_cfg.seerr_compat_numeric_ids {
                    mapped["id"] = existing["id"].clone();
                }
                (StatusCode::OK, Json(mapped)).into_response()
            }
            Ok(None) | Err(_) => json_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "request edit outcome unconfirmed",
            ),
        },
        Err(e) => map_policy_error_status(&e),
    }
}

pub(super) async fn seerr_request_retry(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    principal_ext: Option<Extension<Option<AuthPrincipal>>>,
    headers: HeaderMap,
    AxumPath(request_id): AxumPath<String>,
    Query(raw_params): Query<BTreeMap<String, String>>,
    body: Bytes,
) -> Response {
    let eff_cfg = effective_web_config(&st, eff_cfg_ext.as_ref());
    if !eff_cfg.enable_seerr_compat {
        return StatusCode::NOT_FOUND.into_response();
    }
    let principal = principal_ext.as_ref().and_then(|Extension(p)| p.as_ref());
    if !is_privileged_actor(eff_cfg, principal, &headers, PERM_MANAGE_REQUESTS_BIT) {
        return json_err(
            StatusCode::FORBIDDEN,
            "forbidden: admin or manager role required to retry request",
        );
    }
    if let Err(resp) = reject_unexpected_query_params(&raw_params, &["apikey"]) {
        return resp;
    }
    let opts = match parse_optional_json_body(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    let target_id = if eff_cfg.seerr_compat_numeric_ids {
        RequestTargetId::Numeric(match parse_canonical_numeric_request_id(&request_id) {
            Ok(id) => id,
            Err(resp) => return resp,
        })
    } else {
        RequestTargetId::Native(match validate_request_id(&request_id) {
            Ok(id) => id.to_string(),
            Err(resp) => return resp,
        })
    };

    let Some((native_id, existing)) = (match resolve_global_target_entry(&st, &target_id).await {
        Ok(found) => found,
        Err(resp) => return resp,
    }) else {
        return json_err(StatusCode::NOT_FOUND, "request not found");
    };

    if existing["status"].as_i64() != Some(4) {
        return json_err(StatusCode::CONFLICT, "only failed requests can be retried");
    }

    match st.control.seerr_retry_request(&native_id, opts).await {
        Ok(v) => match super::seerr_request_from_record(&v) {
            Ok(Some(mut mapped)) => {
                if eff_cfg.seerr_compat_numeric_ids {
                    mapped["id"] = existing["id"].clone();
                }
                (StatusCode::OK, Json(mapped)).into_response()
            }
            Ok(None) | Err(_) => json_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "request retry outcome unconfirmed",
            ),
        },
        Err(e) => map_policy_error_status(&e),
    }
}

// =========================================================================
// 2. Issue Delete & IssueComment GET/PUT/DELETE with strict author/admin RBAC
// =========================================================================

pub(super) async fn seerr_issue_delete(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    principal_ext: Option<Extension<Option<AuthPrincipal>>>,
    headers: HeaderMap,
    AxumPath(issue_id): AxumPath<String>,
) -> Response {
    let eff_cfg = effective_web_config(&st, eff_cfg_ext.as_ref());
    if !eff_cfg.enable_seerr_compat {
        return StatusCode::NOT_FOUND.into_response();
    }
    let principal = principal_ext.as_ref().and_then(|Extension(p)| p.as_ref());
    if !is_privileged_actor(eff_cfg, principal, &headers, PERM_MANAGE_ISSUES_BIT) {
        return json_err(
            StatusCode::FORBIDDEN,
            "forbidden: admin or issue manager role required",
        );
    }
    let target = match validate_request_id(&issue_id) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    match st.control.seerr_delete_issue(target).await {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => json_err(StatusCode::NOT_FOUND, "issue not found"),
        Err(e) => seerr_err_response(&e),
    }
}

fn project_comment_value(raw: &Value) -> Value {
    json!({
        "id": raw.get("id").cloned().unwrap_or(Value::Null),
        "issueId": raw.get("issue_id").or_else(|| raw.get("issueId")).cloned().unwrap_or(Value::Null),
        "message": raw.get("body").or_else(|| raw.get("message")).cloned().unwrap_or(json!("")),
        "createdAt": raw.get("created_at").or_else(|| raw.get("createdAt")).cloned().unwrap_or(Value::Null),
        "user": {
            "id": raw.get("user_id").cloned().unwrap_or(Value::Null),
            "username": raw.get("author_name").cloned().unwrap_or(json!("")),
        },
    })
}

fn resolve_comment_actor(
    eff_cfg: &WebConfig,
    principal: Option<&AuthPrincipal>,
    headers: &HeaderMap,
) -> std::result::Result<(Option<String>, bool), Response> {
    let privileged = is_privileged_actor(eff_cfg, principal, headers, PERM_MANAGE_ISSUES_BIT);
    let actor_uid = principal
        .filter(|p| p.kind == "session")
        .and_then(|p| p.user_id.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    if !privileged && actor_uid.is_none() {
        return Err(json_err(
            StatusCode::FORBIDDEN,
            "forbidden: comment author or admin required",
        ));
    }
    Ok((actor_uid, privileged))
}

pub(super) async fn seerr_issue_comment_get(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    principal_ext: Option<Extension<Option<AuthPrincipal>>>,
    headers: HeaderMap,
    AxumPath(comment_id): AxumPath<String>,
) -> Response {
    let eff_cfg = effective_web_config(&st, eff_cfg_ext.as_ref());
    if !eff_cfg.enable_seerr_compat {
        return StatusCode::NOT_FOUND.into_response();
    }
    let target = match validate_request_id(&comment_id) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let principal = principal_ext.as_ref().and_then(|Extension(p)| p.as_ref());
    let (actor_uid, privileged) = match resolve_comment_actor(eff_cfg, principal, &headers) {
        Ok(a) => a,
        Err(resp) => return resp,
    };
    match st
        .control
        .seerr_get_issue_comment(target, actor_uid.as_deref(), privileged)
        .await
    {
        Ok(Some(c)) => Json(project_comment_value(&c)).into_response(),
        Ok(None) => json_err(StatusCode::NOT_FOUND, "issue comment not found"),
        Err(e) => map_policy_error_status(&e),
    }
}

pub(super) async fn seerr_issue_comment_update(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    principal_ext: Option<Extension<Option<AuthPrincipal>>>,
    headers: HeaderMap,
    AxumPath(comment_id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    let eff_cfg = effective_web_config(&st, eff_cfg_ext.as_ref());
    if !eff_cfg.enable_seerr_compat {
        return StatusCode::NOT_FOUND.into_response();
    }
    let target = match validate_request_id(&comment_id) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let new_msg = body
        .get("message")
        .or_else(|| body.get("body"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if new_msg.is_empty() || new_msg.len() > 4096 {
        return json_err(
            StatusCode::BAD_REQUEST,
            "comment message must be 1..=4096 characters",
        );
    }
    let principal = principal_ext.as_ref().and_then(|Extension(p)| p.as_ref());
    let (actor_uid, privileged) = match resolve_comment_actor(eff_cfg, principal, &headers) {
        Ok(a) => a,
        Err(resp) => return resp,
    };
    match st
        .control
        .seerr_update_issue_comment(target, new_msg, actor_uid.as_deref(), privileged)
        .await
    {
        Ok(c) => Json(project_comment_value(&c)).into_response(),
        Err(e) => map_policy_error_status(&e),
    }
}

pub(super) async fn seerr_issue_comment_delete(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    principal_ext: Option<Extension<Option<AuthPrincipal>>>,
    headers: HeaderMap,
    AxumPath(comment_id): AxumPath<String>,
) -> Response {
    let eff_cfg = effective_web_config(&st, eff_cfg_ext.as_ref());
    if !eff_cfg.enable_seerr_compat {
        return StatusCode::NOT_FOUND.into_response();
    }
    let target = match validate_request_id(&comment_id) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let principal = principal_ext.as_ref().and_then(|Extension(p)| p.as_ref());
    let (actor_uid, privileged) = match resolve_comment_actor(eff_cfg, principal, &headers) {
        Ok(a) => a,
        Err(resp) => return resp,
    };
    match st
        .control
        .seerr_delete_issue_comment(target, actor_uid.as_deref(), privileged)
        .await
    {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => json_err(StatusCode::NOT_FOUND, "issue comment not found"),
        Err(e) => map_policy_error_status(&e),
    }
}

// =========================================================================
// 3. Auth Plex & Zero-Oracle Password Reset
// =========================================================================

pub(super) async fn seerr_auth_plex(
    State(st): State<WebAppState>,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    ip_limiter: Option<Extension<Arc<AuthIpLimiter>>>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let eff_cfg = effective_web_config(&st, eff_cfg_ext.as_ref());
    if !eff_cfg.enable_seerr_compat {
        return StatusCode::NOT_FOUND.into_response();
    }
    let raw_sa = connect_info.map(|Extension(ConnectInfo(sa))| sa);
    let peer_ip = resolve_request_client_ip(raw_sa, &headers, eff_cfg.trusted_proxy_hops);
    if !check_auth_ip_rate_limit(ip_limiter.as_ref().map(|Extension(l)| l.as_ref()), peer_ip) {
        return json_err(
            StatusCode::TOO_MANY_REQUESTS,
            "too many authentication attempts; try again later",
        );
    }
    let auth_token = body
        .get("authToken")
        .or_else(|| body.get("auth_token"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    if auth_token.is_empty()
        || auth_token.len() > 2048
        || auth_token
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || c == ';' || c == ',')
    {
        return json_err(StatusCode::BAD_REQUEST, "valid 'authToken' is required");
    }

    let mut sanitized_body = body;
    if let Some(obj) = sanitized_body.as_object_mut() {
        obj.remove("__action");
    }

    match st.control.seerr_authenticate_plex(sanitized_body).await {
        Ok(v) => {
            let mut resp_headers = HeaderMap::new();
            let Some(issued_tok) = v
                .get("token")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| is_safe_session_cookie_token(s))
            else {
                return json_err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "authentication session token missing or invalid",
                );
            };
            let ttl_secs = u64::from(eff_cfg.session_ttl_days.max(1)) * 86_400;
            let cookie_val = build_session_cookie_header(
                issued_tok,
                ttl_secs,
                is_request_secure_for_cfg(&headers, eff_cfg, raw_sa.map(|sa| sa.ip())),
            );
            if let Ok(hv) = HeaderValue::from_str(&cookie_val) {
                resp_headers.insert(header::SET_COOKIE, hv);
            }
            resp_headers.insert(
                header::CACHE_CONTROL,
                HeaderValue::from_static("private, no-store"),
            );
            (StatusCode::OK, resp_headers, Json(project_seerr_user(&v))).into_response()
        }
        Err(MonarrError::Policy(_)) => json_err(
            StatusCode::UNAUTHORIZED,
            "invalid plex authentication token",
        ),
        Err(e) => seerr_err_response(&e),
    }
}

/// Zero-oracle password reset initiation backed by durable SQLite `AuthService`.
///
/// Always returns the exact same generic `200 OK { "status": "ok" }` response
/// regardless of whether the email exists, is disabled, or does not exist.
pub(super) async fn seerr_auth_reset_password_request(
    State(st): State<WebAppState>,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    ip_limiter: Option<Extension<Arc<AuthIpLimiter>>>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let eff_cfg = effective_web_config(&st, eff_cfg_ext.as_ref());
    if !eff_cfg.enable_seerr_compat {
        return StatusCode::NOT_FOUND.into_response();
    }
    let raw_sa = connect_info.map(|Extension(ConnectInfo(sa))| sa);
    let peer_ip = resolve_request_client_ip(raw_sa, &headers, eff_cfg.trusted_proxy_hops);
    if !check_auth_ip_rate_limit(ip_limiter.as_ref().map(|Extension(l)| l.as_ref()), peer_ip) {
        return json_err(
            StatusCode::TOO_MANY_REQUESTS,
            "too many authentication attempts; try again later",
        );
    }
    let email = body
        .get("email")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if email.is_empty()
        || email.len() > 254
        || !email.contains('@')
        || email.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return json_err(StatusCode::BAD_REQUEST, "valid email address is required");
    }

    if let Err(e) = st.control.seerr_request_password_reset(email).await {
        if e.is_module_unavailable() {
            return seerr_err_response(&e);
        }
    }

    let mut resp = (StatusCode::OK, Json(json!({ "status": "ok" }))).into_response();
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    resp
}

pub(super) async fn seerr_auth_reset_password_confirm(
    State(st): State<WebAppState>,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    ip_limiter: Option<Extension<Arc<AuthIpLimiter>>>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    headers: HeaderMap,
    AxumPath(guid): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    let eff_cfg = effective_web_config(&st, eff_cfg_ext.as_ref());
    if !eff_cfg.enable_seerr_compat {
        return StatusCode::NOT_FOUND.into_response();
    }
    let raw_sa = connect_info.map(|Extension(ConnectInfo(sa))| sa);
    let peer_ip = resolve_request_client_ip(raw_sa, &headers, eff_cfg.trusted_proxy_hops);
    if !check_auth_ip_rate_limit(ip_limiter.as_ref().map(|Extension(l)| l.as_ref()), peer_ip) {
        return json_err(
            StatusCode::TOO_MANY_REQUESTS,
            "too many authentication attempts; try again later",
        );
    }
    let password = body.get("password").and_then(Value::as_str).unwrap_or("");
    if password.len() < 8 || password.len() > 1024 || password.chars().any(char::is_control) {
        return json_err(
            StatusCode::BAD_REQUEST,
            "password must be 8..=1024 printable characters",
        );
    }
    let trimmed_guid = guid.trim();
    if trimmed_guid.is_empty() || trimmed_guid.len() > 256 {
        return json_err(
            StatusCode::BAD_REQUEST,
            "invalid or expired password reset token",
        );
    }

    match st
        .control
        .seerr_confirm_password_reset(trimmed_guid, password)
        .await
    {
        Ok(_) => {
            let mut resp = (StatusCode::OK, Json(json!({ "status": "ok" }))).into_response();
            resp.headers_mut().insert(
                header::CACHE_CONTROL,
                HeaderValue::from_static("private, no-store"),
            );
            resp
        }
        Err(MonarrError::Policy(_)) | Err(MonarrError::Parse(_)) => json_err(
            StatusCode::BAD_REQUEST,
            "invalid or expired password reset token",
        ),
        Err(e) => seerr_err_response(&e),
    }
}

// =========================================================================
// 4. User RBAC Settings (main, permissions, password, notifications, watchlist)
// =========================================================================

const FORBIDDEN_SELF_MAIN_SETTINGS_KEYS: &[&str] = &[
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
];

pub(super) async fn seerr_user_settings_main_get(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    principal_ext: Option<Extension<Option<AuthPrincipal>>>,
    headers: HeaderMap,
    AxumPath(user_id): AxumPath<String>,
) -> Response {
    let eff_cfg = effective_web_config(&st, eff_cfg_ext.as_ref());
    if !eff_cfg.enable_seerr_compat {
        return StatusCode::NOT_FOUND.into_response();
    }
    let principal = principal_ext.as_ref().and_then(|Extension(p)| p.as_ref());
    let target = match resolve_seerr_user_id(&st, eff_cfg, principal, &headers, &user_id).await {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    if let Err(resp) =
        resolve_user_scope_actor(&st, eff_cfg, principal, &headers, &target, UserScope::Read).await
    {
        return resp;
    }
    match st.control.seerr_user_settings_get(&target, "main").await {
        Ok(v) => Json(v).into_response(),
        Err(e) => map_policy_error_status(&e),
    }
}

pub(super) async fn seerr_user_settings_main_post(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    principal_ext: Option<Extension<Option<AuthPrincipal>>>,
    headers: HeaderMap,
    AxumPath(user_id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    let eff_cfg = effective_web_config(&st, eff_cfg_ext.as_ref());
    if !eff_cfg.enable_seerr_compat {
        return StatusCode::NOT_FOUND.into_response();
    }
    let principal = principal_ext.as_ref().and_then(|Extension(p)| p.as_ref());
    let target = match resolve_seerr_user_id(&st, eff_cfg, principal, &headers, &user_id).await {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let actor = match resolve_user_scope_actor(
        &st,
        eff_cfg,
        principal,
        &headers,
        &target,
        UserScope::Write,
    )
    .await
    {
        Ok(a) => a,
        Err(resp) => return resp,
    };
    let Some(obj) = body.as_object() else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "request body must be a JSON object",
        );
    };
    if !actor.is_privileged() {
        for &forbidden in FORBIDDEN_SELF_MAIN_SETTINGS_KEYS {
            if obj.contains_key(forbidden) {
                return json_err(
                    StatusCode::FORBIDDEN,
                    format!("forbidden: '{forbidden}' requires MANAGE_USERS or admin permission"),
                );
            }
        }
    }
    if let Err(resp) = actor.check_grants(&body) {
        return resp;
    }
    match update_user_settings(&st, &actor, &target, "main", body).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => map_policy_error_status(&e),
    }
}

pub(super) async fn seerr_user_settings_permissions_get(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    principal_ext: Option<Extension<Option<AuthPrincipal>>>,
    headers: HeaderMap,
    AxumPath(user_id): AxumPath<String>,
) -> Response {
    let eff_cfg = effective_web_config(&st, eff_cfg_ext.as_ref());
    if !eff_cfg.enable_seerr_compat {
        return StatusCode::NOT_FOUND.into_response();
    }
    let principal = principal_ext.as_ref().and_then(|Extension(p)| p.as_ref());
    let target = match resolve_seerr_user_id(&st, eff_cfg, principal, &headers, &user_id).await {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    if let Err(resp) =
        resolve_user_scope_actor(&st, eff_cfg, principal, &headers, &target, UserScope::Read).await
    {
        return resp;
    }
    match st
        .control
        .seerr_user_settings_get(&target, "permissions")
        .await
    {
        Ok(v) => Json(v).into_response(),
        Err(e) => map_policy_error_status(&e),
    }
}

pub(super) async fn seerr_user_settings_permissions_post(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    principal_ext: Option<Extension<Option<AuthPrincipal>>>,
    headers: HeaderMap,
    AxumPath(user_id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    let eff_cfg = effective_web_config(&st, eff_cfg_ext.as_ref());
    if !eff_cfg.enable_seerr_compat {
        return StatusCode::NOT_FOUND.into_response();
    }
    let principal = principal_ext.as_ref().and_then(|Extension(p)| p.as_ref());
    let target = match resolve_seerr_user_id(&st, eff_cfg, principal, &headers, &user_id).await {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let actor = match resolve_user_scope_actor(
        &st,
        eff_cfg,
        principal,
        &headers,
        &target,
        UserScope::Manage,
    )
    .await
    {
        Ok(a) => a,
        Err(resp) => return resp,
    };
    if body.get("permissions").and_then(Value::as_u64).is_none() {
        return json_err(
            StatusCode::BAD_REQUEST,
            "numeric 'permissions' bitmask is required",
        );
    }
    if let Err(resp) = actor.check_grants(&body) {
        return resp;
    }
    match update_user_settings(&st, &actor, &target, "permissions", body).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => map_policy_error_status(&e),
    }
}

pub(super) async fn seerr_user_settings_password_get(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    principal_ext: Option<Extension<Option<AuthPrincipal>>>,
    headers: HeaderMap,
    AxumPath(user_id): AxumPath<String>,
) -> Response {
    let eff_cfg = effective_web_config(&st, eff_cfg_ext.as_ref());
    if !eff_cfg.enable_seerr_compat {
        return StatusCode::NOT_FOUND.into_response();
    }
    let principal = principal_ext.as_ref().and_then(|Extension(p)| p.as_ref());
    let target = match resolve_seerr_user_id(&st, eff_cfg, principal, &headers, &user_id).await {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    if let Err(resp) =
        resolve_user_scope_actor(&st, eff_cfg, principal, &headers, &target, UserScope::Read).await
    {
        return resp;
    }
    match st
        .control
        .seerr_user_settings_get(&target, "password")
        .await
    {
        Ok(v) => Json(v).into_response(),
        Err(e) => map_policy_error_status(&e),
    }
}

pub(super) async fn seerr_user_settings_password_post(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    principal_ext: Option<Extension<Option<AuthPrincipal>>>,
    headers: HeaderMap,
    AxumPath(user_id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    let eff_cfg = effective_web_config(&st, eff_cfg_ext.as_ref());
    if !eff_cfg.enable_seerr_compat {
        return StatusCode::NOT_FOUND.into_response();
    }
    let principal = principal_ext.as_ref().and_then(|Extension(p)| p.as_ref());
    let target = match resolve_seerr_user_id(&st, eff_cfg, principal, &headers, &user_id).await {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let actor = match resolve_user_scope_actor(
        &st,
        eff_cfg,
        principal,
        &headers,
        &target,
        UserScope::Write,
    )
    .await
    {
        Ok(a) => a,
        Err(resp) => return resp,
    };
    let new_pw = body
        .get("newPassword")
        .or_else(|| body.get("password"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if new_pw.len() < 8 || new_pw.len() > 1024 || new_pw.chars().any(char::is_control) {
        return json_err(
            StatusCode::BAD_REQUEST,
            "newPassword must be 8..=1024 printable characters",
        );
    }
    // Changing your own password takes the current one, whatever your role is.
    let actor = if is_own_account(principal, &target) {
        UserScopeActor::SelfUser(target.clone())
    } else {
        actor
    };
    let is_privileged = actor.is_privileged();
    if !is_privileged {
        let current_pw = body
            .get("currentPassword")
            .or_else(|| body.get("current_password"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if current_pw.is_empty()
            || current_pw.len() > 1024
            || current_pw.chars().any(char::is_control)
        {
            return json_err(StatusCode::BAD_REQUEST, "currentPassword is required");
        }
        let Some(p) = principal else {
            return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
        };
        let login_ident = p
            .raw_user
            .as_ref()
            .and_then(|u| u.get("email"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(p.username.as_str());
        if login_ident.starts_with("__") || login_ident.trim().is_empty() {
            return json_err(StatusCode::FORBIDDEN, "currentPassword cannot be verified");
        }
        match st
            .control
            .seerr_authenticate_local(login_ident, current_pw)
            .await
        {
            Ok(auth_res) => {
                if let Some(ephemeral_tok) = auth_res.get("token").and_then(Value::as_str) {
                    let _ = st.control.seerr_logout_session(ephemeral_tok).await;
                }
                let verified_uid = auth_res
                    .pointer("/user/id")
                    .or_else(|| auth_res.get("id"))
                    .and_then(Value::as_str);
                if verified_uid != Some(target.as_str()) {
                    return json_err(StatusCode::FORBIDDEN, "currentPassword is incorrect");
                }
            }
            Err(MonarrError::Policy(_)) => {
                return json_err(StatusCode::FORBIDDEN, "currentPassword is incorrect");
            }
            Err(e) => return seerr_err_response(&e),
        }
    }
    match update_user_settings(&st, &actor, &target, "password", body).await {
        Ok(_) => {
            let mut resp = StatusCode::NO_CONTENT.into_response();
            if !is_privileged {
                if let Some(tok) =
                    extract_session_cookie(&headers).or_else(|| extract_bearer_token(&headers))
                {
                    let _ = st.control.seerr_logout_session(&tok).await;
                }
                let cleared = build_clear_session_cookie_header(is_request_secure_for_cfg(
                    &headers, eff_cfg, None,
                ));
                if let Ok(hv) = HeaderValue::from_str(&cleared) {
                    resp.headers_mut().insert(header::SET_COOKIE, hv);
                }
            }
            resp.headers_mut().insert(
                header::CACHE_CONTROL,
                HeaderValue::from_static("private, no-store"),
            );
            resp
        }
        Err(e) => map_policy_error_status(&e),
    }
}

pub(super) async fn seerr_user_settings_notifications_get(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    principal_ext: Option<Extension<Option<AuthPrincipal>>>,
    headers: HeaderMap,
    AxumPath(user_id): AxumPath<String>,
) -> Response {
    let eff_cfg = effective_web_config(&st, eff_cfg_ext.as_ref());
    if !eff_cfg.enable_seerr_compat {
        return StatusCode::NOT_FOUND.into_response();
    }
    let principal = principal_ext.as_ref().and_then(|Extension(p)| p.as_ref());
    let target = match resolve_seerr_user_id(&st, eff_cfg, principal, &headers, &user_id).await {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    if let Err(resp) =
        resolve_user_scope_actor(&st, eff_cfg, principal, &headers, &target, UserScope::Read).await
    {
        return resp;
    }
    match st
        .control
        .seerr_user_settings_get(&target, "notifications")
        .await
    {
        Ok(v) => Json(v).into_response(),
        Err(e) => map_policy_error_status(&e),
    }
}

pub(super) async fn seerr_user_settings_notifications_post(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    principal_ext: Option<Extension<Option<AuthPrincipal>>>,
    headers: HeaderMap,
    AxumPath(user_id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    let eff_cfg = effective_web_config(&st, eff_cfg_ext.as_ref());
    if !eff_cfg.enable_seerr_compat {
        return StatusCode::NOT_FOUND.into_response();
    }
    let principal = principal_ext.as_ref().and_then(|Extension(p)| p.as_ref());
    let target = match resolve_seerr_user_id(&st, eff_cfg, principal, &headers, &user_id).await {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let actor = match resolve_user_scope_actor(
        &st,
        eff_cfg,
        principal,
        &headers,
        &target,
        UserScope::Write,
    )
    .await
    {
        Ok(a) => a,
        Err(resp) => return resp,
    };
    let Some(obj) = body.as_object() else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "request body must be a JSON object",
        );
    };
    for forbidden in ["permissions", "role", "is_admin", "isAdmin", "enabled"] {
        if obj.contains_key(forbidden) {
            return json_err(
                StatusCode::FORBIDDEN,
                format!("forbidden: '{forbidden}' cannot be modified via notification settings"),
            );
        }
    }
    match update_user_settings(&st, &actor, &target, "notifications", body).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => map_policy_error_status(&e),
    }
}

pub(super) async fn seerr_user_watchlist(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    principal_ext: Option<Extension<Option<AuthPrincipal>>>,
    headers: HeaderMap,
    AxumPath(user_id): AxumPath<String>,
    Query(q): Query<DiscoverPageQuery>,
) -> Response {
    let eff_cfg = effective_web_config(&st, eff_cfg_ext.as_ref());
    if !eff_cfg.enable_seerr_compat {
        return StatusCode::NOT_FOUND.into_response();
    }
    let principal = principal_ext.as_ref().and_then(|Extension(p)| p.as_ref());
    let target = match resolve_seerr_user_id(&st, eff_cfg, principal, &headers, &user_id).await {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    if let Err(resp) =
        resolve_user_scope_actor(&st, eff_cfg, principal, &headers, &target, UserScope::Read).await
    {
        return resp;
    }
    let page = q.page.unwrap_or(1).clamp(1, 50) as usize;
    match st.control.seerr_watchlist_list(&target).await {
        Ok(v) => paginate_json_watchlist(v, page),
        Err(e) => seerr_err_response(&e),
    }
}

// =========================================================================
// 5. Watchlist, Media, OverrideRule, Blocklist & Discovery Extensions
// =========================================================================

fn resolve_watchlist_owner(
    eff_cfg: &WebConfig,
    principal: Option<&AuthPrincipal>,
    headers: &HeaderMap,
) -> std::result::Result<String, Response> {
    if let Some(p) = principal.filter(|p| p.kind == "session") {
        let Some(uid) = p
            .user_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return Err(json_err(
                StatusCode::UNAUTHORIZED,
                "unauthorized: missing verified user id",
            ));
        };
        return Ok(uid.to_string());
    }
    if require_seerr_decision_admin(eff_cfg, principal, headers).is_ok() {
        return Ok("admin".to_string());
    }
    Err(json_err(
        StatusCode::FORBIDDEN,
        "forbidden: verified user session or admin required for watchlist",
    ))
}

fn paginate_json_watchlist(raw: Value, page: usize) -> Response {
    const PAGE_SIZE: usize = 20;
    let items = raw.as_array().cloned().unwrap_or_default();
    let total = items.len();
    let total_pages = total.div_ceil(PAGE_SIZE).max(1);
    let skip = (page.saturating_sub(1)) * PAGE_SIZE;
    let slice: Vec<Value> = items.into_iter().skip(skip).take(PAGE_SIZE).collect();
    Json(json!({
        "page": page,
        "totalPages": total_pages,
        "totalResults": total,
        "results": slice,
    }))
    .into_response()
}

pub(super) async fn seerr_watchlist_get(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    principal_ext: Option<Extension<Option<AuthPrincipal>>>,
    headers: HeaderMap,
    Query(q): Query<DiscoverPageQuery>,
) -> Response {
    watchlist_page(st, eff_cfg_ext, principal_ext, headers, q, false).await
}

async fn watchlist_page(
    st: WebAppState,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    principal_ext: Option<Extension<Option<AuthPrincipal>>>,
    headers: HeaderMap,
    q: DiscoverPageQuery,
    discover: bool,
) -> Response {
    let eff_cfg = effective_web_config(&st, eff_cfg_ext.as_ref());
    if !eff_cfg.enable_seerr_compat {
        return StatusCode::NOT_FOUND.into_response();
    }
    let principal = principal_ext.as_ref().and_then(|Extension(p)| p.as_ref());
    let owner = match resolve_watchlist_owner(eff_cfg, principal, &headers) {
        Ok(o) => o,
        Err(resp) => return resp,
    };
    let page = q.page.unwrap_or(1).clamp(1, 50) as usize;
    match st.control.seerr_watchlist_list(&owner).await {
        Ok(mut v) => {
            if discover {
                use crate::auth::tracking::{filter_feed, Source};
                if let Err(resp) = filter_feed(&st, &mut v, "", Source::Raw).await {
                    return resp;
                }
            }
            crate::auth::with_no_store_private(paginate_json_watchlist(v, page))
        }
        Err(e) => seerr_err_response(&e),
    }
}

pub(super) async fn seerr_watchlist_add(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    principal_ext: Option<Extension<Option<AuthPrincipal>>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let eff_cfg = effective_web_config(&st, eff_cfg_ext.as_ref());
    if !eff_cfg.enable_seerr_compat {
        return StatusCode::NOT_FOUND.into_response();
    }
    let principal = principal_ext.as_ref().and_then(|Extension(p)| p.as_ref());
    let owner = match resolve_watchlist_owner(eff_cfg, principal, &headers) {
        Ok(o) => o,
        Err(resp) => return resp,
    };
    let Some(_tmdb_id) = body
        .get("tmdbId")
        .or_else(|| body.get("tmdb_id"))
        .and_then(Value::as_u64)
        .filter(|&id| id > 0)
    else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "positive integer 'tmdbId' is required",
        );
    };
    let media_type = body
        .get("mediaType")
        .or_else(|| body.get("media_type"))
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    if media_type != "movie" && media_type != "tv" {
        return json_err(
            StatusCode::BAD_REQUEST,
            "invalid 'mediaType'; expected 'movie' or 'tv'",
        );
    }
    match st.control.seerr_watchlist_add(&owner, body).await {
        Ok(v) => (StatusCode::CREATED, Json(v)).into_response(),
        Err(e) => seerr_err_response(&e),
    }
}

pub(super) async fn seerr_watchlist_delete(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    principal_ext: Option<Extension<Option<AuthPrincipal>>>,
    headers: HeaderMap,
    Query(query): Query<crate::auth::ListTitleQuery>,
    AxumPath(raw_tmdb_id): AxumPath<String>,
) -> Response {
    let eff_cfg = effective_web_config(&st, eff_cfg_ext.as_ref());
    if !eff_cfg.enable_seerr_compat {
        return StatusCode::NOT_FOUND.into_response();
    }
    let principal = principal_ext.as_ref().and_then(|Extension(p)| p.as_ref());
    let owner = match resolve_watchlist_owner(eff_cfg, principal, &headers) {
        Ok(o) => o,
        Err(resp) => return resp,
    };
    let tmdb_id = match parse_positive_u64(&raw_tmdb_id, "tmdbId") {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    match st
        .control
        .seerr_watchlist_remove(&owner, tmdb_id, query.kind.map(Into::into))
        .await
    {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => json_err(StatusCode::NOT_FOUND, "watchlist item not found"),
        Err(e) => seerr_err_response(&e),
    }
}

pub(super) async fn seerr_media_list(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    Query(raw_params): Query<BTreeMap<String, String>>,
) -> Response {
    let eff_cfg = effective_web_config(&st, eff_cfg_ext.as_ref());
    if !eff_cfg.enable_seerr_compat {
        return StatusCode::NOT_FOUND.into_response();
    }
    let take = raw_params
        .get("take")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(20)
        .clamp(1, 50);
    let skip = raw_params
        .get("skip")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(0);
    let filter = raw_params
        .get("filter")
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_else(|| "all".to_string());

    let raw = match st.control.seerr_media_list().await {
        Ok(v) => v,
        Err(e) => return seerr_err_response(&e),
    };
    let mut projected: Vec<Value> = raw
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|v| match filter.as_str() {
            "available" => v["status"].as_i64() == Some(5),
            "partial" => v["status"].as_i64() == Some(4),
            "processing" => v["status"].as_i64() == Some(3),
            "pending" => v["status"].as_i64() == Some(2),
            "blocklisted" => v["blocklisted"].as_bool() == Some(true),
            _ => true,
        })
        .collect();

    projected.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
    let total = projected.len();
    let pages = total.div_ceil(take).max(1);
    let page = (skip / take) + 1;
    let slice: Vec<Value> = projected.into_iter().skip(skip).take(take).collect();
    Json(json!({
        "pageInfo": {
            "pages": pages,
            "pageSize": take,
            "results": total,
            "page": page,
        },
        "results": slice,
    }))
    .into_response()
}

pub(super) async fn seerr_media_status_update(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    principal_ext: Option<Extension<Option<AuthPrincipal>>>,
    headers: HeaderMap,
    AxumPath((media_id, status)): AxumPath<(String, String)>,
    body: Bytes,
) -> Response {
    let eff_cfg = effective_web_config(&st, eff_cfg_ext.as_ref());
    if !eff_cfg.enable_seerr_compat {
        return StatusCode::NOT_FOUND.into_response();
    }
    let principal = principal_ext.as_ref().and_then(|Extension(p)| p.as_ref());
    if let Err(resp) = require_seerr_decision_admin(eff_cfg, principal, &headers) {
        return resp;
    }
    let target = match validate_request_id(&media_id) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    if let Err(resp) = parse_optional_json_body(&body) {
        return resp;
    }
    match st.control.seerr_media_set_status(target, &status).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => seerr_err_response(&e),
    }
}

pub(super) async fn seerr_media_delete(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    principal_ext: Option<Extension<Option<AuthPrincipal>>>,
    headers: HeaderMap,
    AxumPath(media_id): AxumPath<String>,
) -> Response {
    let eff_cfg = effective_web_config(&st, eff_cfg_ext.as_ref());
    if !eff_cfg.enable_seerr_compat {
        return StatusCode::NOT_FOUND.into_response();
    }
    let principal = principal_ext.as_ref().and_then(|Extension(p)| p.as_ref());
    if let Err(resp) = require_seerr_decision_admin(eff_cfg, principal, &headers) {
        return resp;
    }
    let target = match validate_request_id(&media_id) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    match st.control.seerr_media_delete(target).await {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => json_err(StatusCode::NOT_FOUND, "media item not found"),
        Err(e) => seerr_err_response(&e),
    }
}

fn validate_override_rule_payload(body: &Value) -> std::result::Result<(), Response> {
    let Some(obj) = body.as_object() else {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "overrideRule body must be a JSON object",
        ));
    };
    if let Some(rf) = obj.get("rootFolder") {
        if !rf.is_null() {
            let Some(s) = rf.as_str() else {
                return Err(json_err(
                    StatusCode::BAD_REQUEST,
                    "invalid 'rootFolder'; expected string",
                ));
            };
            validate_safe_root_folder(s)?;
        }
    }
    if let Some(pid) = obj.get("profileId") {
        if !pid.is_null() && pid.as_i64().is_none_or(|n| n <= 0) {
            return Err(json_err(StatusCode::BAD_REQUEST, "invalid 'profileId'"));
        }
    }
    let _ = validate_optional_tags(obj.get("tags"))?;
    Ok(())
}

pub(super) async fn seerr_override_rules_list(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    principal_ext: Option<Extension<Option<AuthPrincipal>>>,
    headers: HeaderMap,
) -> Response {
    let eff_cfg = effective_web_config(&st, eff_cfg_ext.as_ref());
    if !eff_cfg.enable_seerr_compat {
        return StatusCode::NOT_FOUND.into_response();
    }
    let principal = principal_ext.as_ref().and_then(|Extension(p)| p.as_ref());
    if let Err(resp) = require_seerr_decision_admin(eff_cfg, principal, &headers) {
        return resp;
    }
    match st.control.seerr_override_rules_list().await {
        Ok(v) => Json(v).into_response(),
        Err(e) => seerr_err_response(&e),
    }
}

pub(super) async fn seerr_override_rules_create(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    principal_ext: Option<Extension<Option<AuthPrincipal>>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let eff_cfg = effective_web_config(&st, eff_cfg_ext.as_ref());
    if !eff_cfg.enable_seerr_compat {
        return StatusCode::NOT_FOUND.into_response();
    }
    let principal = principal_ext.as_ref().and_then(|Extension(p)| p.as_ref());
    if let Err(resp) = require_seerr_decision_admin(eff_cfg, principal, &headers) {
        return resp;
    }
    if let Err(resp) = validate_override_rule_payload(&body) {
        return resp;
    }
    match st.control.seerr_override_rule_create(body).await {
        Ok(v) => (StatusCode::CREATED, Json(v)).into_response(),
        Err(e) => seerr_err_response(&e),
    }
}

pub(super) async fn seerr_override_rules_update(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    principal_ext: Option<Extension<Option<AuthPrincipal>>>,
    headers: HeaderMap,
    AxumPath(raw_rule_id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    let eff_cfg = effective_web_config(&st, eff_cfg_ext.as_ref());
    if !eff_cfg.enable_seerr_compat {
        return StatusCode::NOT_FOUND.into_response();
    }
    let principal = principal_ext.as_ref().and_then(|Extension(p)| p.as_ref());
    if let Err(resp) = require_seerr_decision_admin(eff_cfg, principal, &headers) {
        return resp;
    }
    let rule_id = match parse_positive_u64(&raw_rule_id, "ruleId") {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    if let Err(resp) = validate_override_rule_payload(&body) {
        return resp;
    }
    match st.control.seerr_override_rule_update(rule_id, body).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => seerr_err_response(&e),
    }
}

pub(super) async fn seerr_override_rules_delete(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    principal_ext: Option<Extension<Option<AuthPrincipal>>>,
    headers: HeaderMap,
    AxumPath(raw_rule_id): AxumPath<String>,
) -> Response {
    let eff_cfg = effective_web_config(&st, eff_cfg_ext.as_ref());
    if !eff_cfg.enable_seerr_compat {
        return StatusCode::NOT_FOUND.into_response();
    }
    let principal = principal_ext.as_ref().and_then(|Extension(p)| p.as_ref());
    if let Err(resp) = require_seerr_decision_admin(eff_cfg, principal, &headers) {
        return resp;
    }
    let rule_id = match parse_positive_u64(&raw_rule_id, "ruleId") {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    match st.control.seerr_override_rule_delete(rule_id).await {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => json_err(StatusCode::NOT_FOUND, "override rule not found"),
        Err(e) => seerr_err_response(&e),
    }
}

pub(super) async fn seerr_blocklist_list(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    principal_ext: Option<Extension<Option<AuthPrincipal>>>,
    headers: HeaderMap,
    Query(raw_params): Query<BTreeMap<String, String>>,
) -> Response {
    let eff_cfg = effective_web_config(&st, eff_cfg_ext.as_ref());
    if !eff_cfg.enable_seerr_compat {
        return StatusCode::NOT_FOUND.into_response();
    }
    let principal = principal_ext.as_ref().and_then(|Extension(p)| p.as_ref());
    if let Err(resp) = require_seerr_decision_admin(eff_cfg, principal, &headers) {
        return resp;
    }
    let take = raw_params
        .get("take")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(20)
        .clamp(1, 50);
    let skip = raw_params
        .get("skip")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(0);
    let raw = match st.control.seerr_blocklist_list().await {
        Ok(v) => v,
        Err(e) => return seerr_err_response(&e),
    };
    let items = raw.as_array().cloned().unwrap_or_default();
    let total = items.len();
    let pages = total.div_ceil(take).max(1);
    let page = (skip / take) + 1;
    let slice: Vec<Value> = items.into_iter().skip(skip).take(take).collect();
    Json(json!({
        "pageInfo": {
            "pages": pages,
            "pageSize": take,
            "results": total,
            "page": page,
        },
        "results": slice,
    }))
    .into_response()
}

pub(super) async fn seerr_blocklist_add(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    principal_ext: Option<Extension<Option<AuthPrincipal>>>,
    headers: HeaderMap,
    Json(mut body): Json<Value>,
) -> Response {
    let eff_cfg = effective_web_config(&st, eff_cfg_ext.as_ref());
    if !eff_cfg.enable_seerr_compat {
        return StatusCode::NOT_FOUND.into_response();
    }
    let principal = principal_ext.as_ref().and_then(|Extension(p)| p.as_ref());
    if let Err(resp) = require_seerr_decision_admin(eff_cfg, principal, &headers) {
        return resp;
    }
    let Some(tmdb_id) = body
        .get("tmdbId")
        .or_else(|| body.get("tmdb_id"))
        .and_then(Value::as_u64)
        .filter(|&id| id > 0)
    else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "positive integer 'tmdbId' is required",
        );
    };
    let media_type = body
        .get("mediaType")
        .or_else(|| body.get("media_type"))
        .or_else(|| body.get("kind"))
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_else(|| "movie".to_string());
    if media_type != "movie" && media_type != "tv" {
        return json_err(
            StatusCode::BAD_REQUEST,
            "invalid 'mediaType'; expected 'movie' or 'tv'",
        );
    }
    if let Some(obj) = body.as_object_mut() {
        obj.insert("mediaType".into(), json!(media_type));
        if let Some(uid) = principal.and_then(|p| p.user_id.as_deref()) {
            obj.insert("userId".into(), json!(uid));
        }
    }
    let title = body
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Blocked Movie")
        .to_string();
    match st.control.seerr_blocklist_add(body).await {
        Ok(v) => {
            if media_type == "movie" {
                let _ = st
                    .control
                    .movie_exclusion_add(json!({
                        "tmdb_id": tmdb_id,
                        "title": title,
                    }))
                    .await;
            }
            (StatusCode::CREATED, Json(v)).into_response()
        }
        Err(e) => seerr_err_response(&e),
    }
}

pub(super) async fn seerr_blocklist_delete(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    principal_ext: Option<Extension<Option<AuthPrincipal>>>,
    headers: HeaderMap,
    Query(query): Query<crate::auth::ListTitleQuery>,
    AxumPath(raw_tmdb_id): AxumPath<String>,
) -> Response {
    let eff_cfg = effective_web_config(&st, eff_cfg_ext.as_ref());
    if !eff_cfg.enable_seerr_compat {
        return StatusCode::NOT_FOUND.into_response();
    }
    let principal = principal_ext.as_ref().and_then(|Extension(p)| p.as_ref());
    if let Err(resp) = require_seerr_decision_admin(eff_cfg, principal, &headers) {
        return resp;
    }
    let tmdb_id = match parse_positive_u64(&raw_tmdb_id, "tmdbId") {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    match st
        .control
        .seerr_blocklist_remove(tmdb_id, query.kind.map(Into::into))
        .await
    {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => json_err(StatusCode::NOT_FOUND, "blocklist entry not found"),
        Err(e) => seerr_err_response(&e),
    }
}

// =========================================================================
// 6. Discovery Extensions & Durable Media/Blocklist Enrichment
// =========================================================================

pub(super) async fn enrich_discover_media_info(st: &WebAppState, page_json: &mut Value) {
    let Some(results) = page_json.get_mut("results").and_then(Value::as_array_mut) else {
        return;
    };
    if results.is_empty() {
        return;
    }
    let blocklisted: HashSet<(String, u64)> = st
        .control
        .seerr_blocklist_list()
        .await
        .ok()
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default()
        .into_iter()
        .filter_map(|e| {
            let tid = e
                .get("tmdbId")
                .or_else(|| e.get("tmdb_id"))
                .and_then(Value::as_u64)?;
            let mt = e
                .get("mediaType")
                .or_else(|| e.get("media_type"))
                .and_then(Value::as_str)?
                .to_ascii_lowercase();
            Some((mt, tid))
        })
        .collect();

    let media_statuses: HashMap<(String, u64), i64> = st
        .control
        .seerr_media_list()
        .await
        .ok()
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default()
        .into_iter()
        .filter_map(|m| {
            let tid = m.get("tmdbId").and_then(Value::as_u64)?;
            let mt = m
                .get("mediaType")
                .and_then(Value::as_str)?
                .to_ascii_lowercase();
            let status = m.get("status").and_then(Value::as_i64)?;
            Some(((mt, tid), status))
        })
        .collect();

    if blocklisted.is_empty() && media_statuses.is_empty() {
        return;
    }

    for item in results.iter_mut() {
        let Some(tid) = item.get("id").and_then(Value::as_u64) else {
            continue;
        };
        let mt = item
            .get("mediaType")
            .and_then(Value::as_str)
            .unwrap_or("movie")
            .to_ascii_lowercase();
        let key = (mt, tid);
        let is_bl = blocklisted.contains(&key);
        let status_override = media_statuses.get(&key).copied();
        if !is_bl && status_override.is_none() {
            continue;
        }
        let Some(item_obj) = item.as_object_mut() else {
            continue;
        };
        let info = item_obj
            .entry("mediaInfo".to_string())
            .or_insert_with(|| json!({ "status": 1 }));
        if let Some(info_obj) = info.as_object_mut() {
            if let Some(code) = status_override {
                info_obj.insert("status".into(), json!(code));
            }
            if is_bl {
                info_obj.insert("blocklisted".into(), json!(true));
            }
        }
    }
}

async fn run_genreslider(st: &WebAppState, kind: &str) -> Response {
    match st
        .control
        .submit_request(json!({
            "__discover": {
                "mode": "genres",
                "kind": kind,
            }
        }))
        .await
    {
        Ok(v) => {
            let list = v
                .get("genres")
                .and_then(Value::as_array)
                .cloned()
                .or_else(|| v.as_array().cloned())
                .unwrap_or_default();
            let slider: Vec<Value> = list
                .into_iter()
                .map(|g| {
                    json!({
                        "id": g.get("id").cloned().unwrap_or(Value::Null),
                        "name": g.get("name").cloned().unwrap_or(json!("")),
                        "backdrops": [],
                    })
                })
                .collect();
            Json(Value::Array(slider)).into_response()
        }
        Err(e) => seerr_err_response(&e),
    }
}

pub(super) async fn seerr_discover_genreslider_movie(State(st): State<WebAppState>) -> Response {
    run_genreslider(&st, "movie").await
}

pub(super) async fn seerr_discover_genreslider_tv(State(st): State<WebAppState>) -> Response {
    run_genreslider(&st, "tv").await
}

pub(super) async fn seerr_discover_keyword(
    State(st): State<WebAppState>,
    AxumPath(raw_id): AxumPath<String>,
    Query(q): Query<DiscoverPageQuery>,
) -> Response {
    let keyword_id = match parse_positive_u64(&raw_id, "keyword id") {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let page = q.page.unwrap_or(1).clamp(1, 50);
    run_discover_list(
        &st,
        json!({
            "mode": "discover",
            "kind": "movie",
            "keyword": keyword_id.to_string(),
            "page": page,
        }),
        Some("movie"),
        page,
    )
    .await
}

pub(super) async fn seerr_discover_studio(
    State(st): State<WebAppState>,
    AxumPath(raw_id): AxumPath<String>,
    Query(q): Query<DiscoverPageQuery>,
) -> Response {
    let studio_id = match parse_positive_u64(&raw_id, "studio id") {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let page = q.page.unwrap_or(1).clamp(1, 50);
    run_discover_list(
        &st,
        json!({
            "mode": "discover",
            "kind": "movie",
            "studio": studio_id.to_string(),
            "page": page,
        }),
        Some("movie"),
        page,
    )
    .await
}

pub(super) async fn seerr_discover_network(
    State(st): State<WebAppState>,
    AxumPath(raw_id): AxumPath<String>,
    Query(q): Query<DiscoverPageQuery>,
) -> Response {
    let network_id = match parse_positive_u64(&raw_id, "network id") {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let page = q.page.unwrap_or(1).clamp(1, 50);
    run_discover_list(
        &st,
        json!({
            "mode": "discover",
            "kind": "tv",
            "network": network_id.to_string(),
            "page": page,
        }),
        Some("tv"),
        page,
    )
    .await
}

pub(super) async fn seerr_discover_watchlist(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    principal_ext: Option<Extension<Option<AuthPrincipal>>>,
    headers: HeaderMap,
    Query(q): Query<DiscoverPageQuery>,
) -> Response {
    watchlist_page(st, eff_cfg_ext, principal_ext, headers, q, true).await
}

// =========================================================================
// 7. P00-B Track 4B-1: Native Requests Extensions & 21 Required Seerr v1 Ops
// =========================================================================

fn parse_non_negative_u64(raw: &str, field: &str) -> std::result::Result<u64, Response> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || (trimmed.len() > 1 && trimmed.starts_with('0'))
        || !trimmed.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            format!("invalid non-negative integer {field}"),
        ));
    }
    trimmed.parse::<u64>().map_err(|_| {
        json_err(
            StatusCode::BAD_REQUEST,
            format!("invalid non-negative integer {field}"),
        )
    })
}

fn require_native_operator_auth(
    eff_cfg: &WebConfig,
    principal: Option<&AuthPrincipal>,
    headers: &HeaderMap,
) -> std::result::Result<(), Response> {
    if let Some(p) = principal {
        if p.is_admin || p.role.eq_ignore_ascii_case("manager") {
            return Ok(());
        }
        return Err(json_err(
            StatusCode::FORBIDDEN,
            "forbidden: admin or manager permission required",
        ));
    }
    if eff_cfg
        .auth_token
        .as_ref()
        .is_some_and(|t| !t.expose_secret().trim().is_empty())
        && crate::check_auth(eff_cfg, headers)
    {
        return Ok(());
    }
    Err(json_err(StatusCode::UNAUTHORIZED, "unauthorized"))
}

fn require_native_admin_auth(
    eff_cfg: &WebConfig,
    principal: Option<&AuthPrincipal>,
    headers: &HeaderMap,
) -> std::result::Result<(), Response> {
    if let Some(p) = principal {
        if p.is_admin {
            return Ok(());
        }
        return Err(json_err(
            StatusCode::FORBIDDEN,
            "forbidden: admin permission required",
        ));
    }
    if eff_cfg
        .auth_token
        .as_ref()
        .is_some_and(|t| !t.expose_secret().trim().is_empty())
        && crate::check_auth(eff_cfg, headers)
    {
        return Ok(());
    }
    Err(json_err(StatusCode::UNAUTHORIZED, "unauthorized"))
}

struct DetachQueryParams {
    is_4k: Option<bool>,
    dry_run: bool,
    review_digest: Option<String>,
}

fn parse_bool_query_param(k: &str, v: &str) -> std::result::Result<bool, Response> {
    match v.trim().to_ascii_lowercase().as_str() {
        "true" | "1" => Ok(true),
        "false" | "0" => Ok(false),
        _ => Err(json_err(
            StatusCode::BAD_REQUEST,
            format!("invalid boolean query parameter '{k}'"),
        )),
    }
}

fn parse_detach_query(
    raw_pairs: &[(String, String)],
) -> std::result::Result<DetachQueryParams, Response> {
    let mut is_4k: Option<bool> = None;
    let mut dry_run: Option<bool> = None;
    let mut review_digest: Option<String> = None;
    for (k, v) in raw_pairs {
        match k.as_str() {
            "is4k" | "is_4k" => {
                let val = parse_bool_query_param(k, v)?;
                if let Some(prev) = is_4k {
                    if prev != val {
                        return Err(json_err(
                            StatusCode::BAD_REQUEST,
                            "conflicting 'is4k' and 'is_4k' query parameters",
                        ));
                    }
                }
                is_4k = Some(val);
            }
            "dry_run" => {
                let val = parse_bool_query_param(k, v)?;
                if let Some(prev) = dry_run {
                    if prev != val {
                        return Err(json_err(
                            StatusCode::BAD_REQUEST,
                            "conflicting 'dry_run' query parameters",
                        ));
                    }
                }
                dry_run = Some(val);
            }
            "review_digest" | "confirm_token" => {
                let trimmed = v.trim();
                if !trimmed.is_empty() {
                    if let Some(ref prev) = review_digest {
                        if prev != trimmed {
                            return Err(json_err(
                                StatusCode::BAD_REQUEST,
                                "conflicting confirmation token query parameters",
                            ));
                        }
                    }
                    review_digest = Some(trimmed.to_string());
                }
            }
            _ => {
                return Err(json_err(
                    StatusCode::BAD_REQUEST,
                    format!("unsupported query parameter '{k}'"),
                ));
            }
        }
    }
    Ok(DetachQueryParams {
        is_4k,
        dry_run: dry_run.unwrap_or(true),
        review_digest,
    })
}

fn require_native_any_auth(
    eff_cfg: &WebConfig,
    principal: Option<&AuthPrincipal>,
    headers: &HeaderMap,
) -> std::result::Result<(), Response> {
    if principal.is_some() {
        return Ok(());
    }
    if eff_cfg
        .auth_token
        .as_ref()
        .is_some_and(|t| !t.expose_secret().trim().is_empty())
        && crate::check_auth(eff_cfg, headers)
    {
        return Ok(());
    }
    Err(json_err(StatusCode::UNAUTHORIZED, "unauthorized"))
}

async fn load_native_quality_profiles(st: &WebAppState, kind: MediaKind) -> Vec<Value> {
    let raw = match st.control.quality_profiles_list(Some(kind)).await {
        Ok(v) => Some(v),
        Err(_) => match kind {
            MediaKind::Movie => st.control.radarr_compat_quality_profiles().await.ok(),
            MediaKind::Tv => st.control.sonarr_compat_quality_profiles().await.ok(),
            _ => None,
        },
    };
    let arr = raw
        .and_then(|v| {
            v.as_array().cloned().or_else(|| {
                v.get("profiles")
                    .or_else(|| v.get("items"))
                    .and_then(Value::as_array)
                    .cloned()
            })
        })
        .unwrap_or_default();
    let mut out: Vec<Value> = arr
        .into_iter()
        .enumerate()
        .map(|(idx, p)| {
            let id = p
                .get("id")
                .and_then(Value::as_i64)
                .filter(|&n| n > 0)
                .unwrap_or((idx + 1) as i64);
            let name = p
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("HD-1080p")
                .to_string();
            json!({ "id": id, "name": name })
        })
        .collect();
    if out.is_empty() {
        out.push(json!({ "id": 1, "name": "HD-1080p" }));
        out.push(json!({ "id": 2, "name": "Ultra-HD" }));
    }
    out
}

async fn load_native_root_folders(st: &WebAppState, kind: MediaKind) -> Vec<Value> {
    let compat_raw = match kind {
        MediaKind::Movie => st.control.radarr_compat_root_folders().await.ok(),
        MediaKind::Tv => st.control.sonarr_compat_root_folders().await.ok(),
        _ => None,
    };
    let mut folders: Vec<Value> = compat_raw
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default()
        .into_iter()
        .enumerate()
        .filter_map(|(idx, f)| {
            let path = f
                .get("path")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())?;
            let id = f
                .get("id")
                .and_then(Value::as_i64)
                .filter(|&n| n > 0)
                .unwrap_or((idx + 1) as i64);
            let free_space = f.get("freeSpace").and_then(Value::as_u64).unwrap_or(0);
            Some(json!({
                "id": id,
                "path": path,
                "freeSpace": free_space,
            }))
        })
        .collect();
    if folders.is_empty() {
        if let Ok(cfg) = st.control.get_redacted_config().await {
            let ptr = match kind {
                MediaKind::Movie => "/media/movie_root",
                MediaKind::Tv => "/media/tv_root",
                _ => "",
            };
            if let Some(p) = cfg
                .pointer(ptr)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                folders.push(json!({
                    "id": 1,
                    "path": p,
                    "freeSpace": 0,
                }));
            }
        }
    }
    if folders.is_empty() {
        let default_path = match kind {
            MediaKind::Movie => "/media/movies",
            MediaKind::Tv => "/media/tv",
            _ => "/media",
        };
        folders.push(json!({ "id": 1, "path": default_path, "freeSpace": 0 }));
    }
    folders
}

async fn build_native_service_projection(st: &WebAppState, kind: MediaKind) -> Value {
    let profiles = load_native_quality_profiles(st, kind).await;
    let root_folders = load_native_root_folders(st, kind).await;
    let active_dir = root_folders
        .first()
        .and_then(|f| f.get("path"))
        .and_then(Value::as_str)
        .unwrap_or("/media")
        .to_string();
    let active_profile_id = profiles
        .first()
        .and_then(|p| p.get("id"))
        .and_then(Value::as_i64)
        .unwrap_or(1);
    let name = match kind {
        MediaKind::Movie => "Monarr Movies",
        MediaKind::Tv => "Monarr TV",
        _ => "Monarr Media",
    };
    json!({
        "server": {
            "id": 0,
            "name": name,
            "is4k": false,
            "isDefault": true,
            "activeDirectory": active_dir,
            "activeProfileId": active_profile_id,
            "activeTags": [],
            "externalUrl": Value::Null,
        },
        "profiles": profiles,
        "rootFolders": root_folders,
        "tags": [],
    })
}

fn csv_matches_candidates(rule_csv: &str, candidates: &[String]) -> bool {
    let rule_tokens: Vec<String> = rule_csv
        .split(',')
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    if rule_tokens.is_empty() {
        return true;
    }
    candidates.iter().any(|c| {
        let norm = c.trim().to_ascii_lowercase();
        !norm.is_empty() && rule_tokens.iter().any(|t| t == &norm)
    })
}

fn collect_string_tokens(val: Option<&Value>) -> Vec<String> {
    match val {
        Some(Value::String(s)) => s
            .split(',')
            .map(|p| p.trim().to_string())
            .filter(|p| !p.is_empty())
            .collect(),
        Some(Value::Number(n)) => vec![n.to_string()],
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|item| {
                item.as_str()
                    .map(|s| s.trim().to_string())
                    .or_else(|| item.as_i64().map(|n| n.to_string()))
                    .or_else(|| {
                        item.get("id")
                            .and_then(Value::as_i64)
                            .map(|n| n.to_string())
                    })
                    .filter(|s| !s.is_empty())
            })
            .collect(),
        _ => Vec::new(),
    }
}

fn evaluate_override_rules_json(rules: &[Value], params: &Value) -> Value {
    let media_type = params
        .get("mediaType")
        .or_else(|| params.get("kind"))
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_else(|| "movie".to_string());
    let is_tv = media_type == "tv";
    let is_movie = media_type == "movie";

    let user_tokens = collect_string_tokens(
        params
            .get("userId")
            .or_else(|| params.get("user_id"))
            .or_else(|| params.get("users")),
    );
    let lang_tokens = collect_string_tokens(
        params
            .get("language")
            .or_else(|| params.get("originalLanguage")),
    );
    let genre_tokens = collect_string_tokens(params.get("genres").or_else(|| params.get("genre")));
    let kw_tokens = collect_string_tokens(params.get("keywords"));

    for rule in rules {
        let radarr_sid = rule.get("radarrServiceId").and_then(Value::as_i64);
        let sonarr_sid = rule.get("sonarrServiceId").and_then(Value::as_i64);
        if is_movie && sonarr_sid.is_some() && radarr_sid.is_none() {
            continue;
        }
        if is_tv && radarr_sid.is_some() && sonarr_sid.is_none() {
            continue;
        }
        if let Some(users_csv) = rule.get("users").and_then(Value::as_str) {
            if !users_csv.trim().is_empty() && !csv_matches_candidates(users_csv, &user_tokens) {
                continue;
            }
        }
        if let Some(lang_csv) = rule.get("language").and_then(Value::as_str) {
            if !lang_csv.trim().is_empty() && !csv_matches_candidates(lang_csv, &lang_tokens) {
                continue;
            }
        }
        if let Some(genre_csv) = rule.get("genre").and_then(Value::as_str) {
            if !genre_csv.trim().is_empty() && !csv_matches_candidates(genre_csv, &genre_tokens) {
                continue;
            }
        }
        if let Some(kw_csv) = rule.get("keywords").and_then(Value::as_str) {
            if !kw_csv.trim().is_empty() && !csv_matches_candidates(kw_csv, &kw_tokens) {
                continue;
            }
        }

        let server_id = if is_tv { sonarr_sid } else { radarr_sid };
        let profile_id = rule.get("profileId").and_then(Value::as_i64);
        let root_folder = rule.get("rootFolder").and_then(Value::as_str);
        let tags = rule
            .get("tags")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        return json!({
            "matched": true,
            "matchedRuleId": rule.get("id").cloned().unwrap_or(Value::Null),
            "mediaType": media_type,
            "is4k": params.get("is4k").and_then(Value::as_bool).unwrap_or(false),
            "profileId": profile_id,
            "rootFolder": root_folder,
            "serverId": server_id,
            "tags": tags,
            "rule": rule,
        });
    }

    json!({
        "matched": false,
        "matchedRuleId": Value::Null,
        "mediaType": media_type,
        "is4k": params.get("is4k").and_then(Value::as_bool).unwrap_or(false),
        "profileId": Value::Null,
        "rootFolder": Value::Null,
        "serverId": Value::Null,
        "tags": [],
        "rule": Value::Null,
    })
}

async fn build_native_media_watch_data(st: &WebAppState, media_id: &str) -> Value {
    let media_items = st
        .control
        .seerr_media_list()
        .await
        .ok()
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();
    let matched_media = media_items
        .iter()
        .find(|m| m.get("id").and_then(Value::as_str) == Some(media_id));

    let history_raw = st.control.activity_history(Some(media_id), 100).await.ok();
    let history_rows = history_raw
        .and_then(|v| {
            v.as_array().cloned().or_else(|| {
                v.get("events")
                    .or_else(|| v.get("items"))
                    .or_else(|| v.get("history"))
                    .and_then(Value::as_array)
                    .cloned()
            })
        })
        .unwrap_or_default();

    let plex_sessions_raw = st.control.plex_sessions().await.ok();
    let active_sessions: Vec<Value> = plex_sessions_raw
        .and_then(|v| {
            v.as_array().cloned().or_else(|| {
                v.get("sessions")
                    .or_else(|| v.get("items"))
                    .and_then(Value::as_array)
                    .cloned()
            })
        })
        .unwrap_or_default();

    let mut play_count = 0usize;
    let mut viewers: Vec<String> = Vec::new();
    for ev in &history_rows {
        let kind = ev
            .get("event_type")
            .or_else(|| ev.get("kind"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        if kind.contains("play") || kind.contains("watch") || kind.contains("stop") {
            play_count += 1;
            if let Some(u) = ev
                .get("username")
                .or_else(|| ev.get("user"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if !viewers.iter().any(|x| x == u) {
                    viewers.push(u.to_string());
                }
            }
        }
    }
    let matched_title = matched_media
        .and_then(|m| m.get("title"))
        .and_then(Value::as_str)
        .map(str::to_ascii_lowercase);
    for sess in &active_sessions {
        let same_item = sess.get("catalog_item_id").and_then(Value::as_str) == Some(media_id)
            || matched_title.as_deref().is_some_and(|t| {
                sess.get("title")
                    .and_then(Value::as_str)
                    .is_some_and(|st_t| st_t.eq_ignore_ascii_case(t))
            });
        if same_item {
            play_count += 1;
            if let Some(u) = sess
                .get("user")
                .or_else(|| sess.get("username"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if !viewers.iter().any(|x| x == u) {
                    viewers.push(u.to_string());
                }
            }
        }
    }

    let users_json: Vec<Value> = viewers
        .into_iter()
        .map(|u| json!({ "username": u }))
        .collect();
    json!({
        "mediaId": media_id,
        "data": {
            "playCount": play_count,
            "playCount7Days": play_count,
            "playCount30Days": play_count,
            "users": users_json,
        },
        "data4k": {
            "playCount": 0,
            "playCount7Days": 0,
            "playCount30Days": 0,
            "users": [],
        },
    })
}

// --- Native `/api/v1/requests/*` handlers (work with `enable_seerr_compat == false`) ---

pub(super) async fn native_requests_service_defaults(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    principal_ext: Option<Extension<Option<AuthPrincipal>>>,
    headers: HeaderMap,
) -> Response {
    let eff_cfg = effective_web_config(&st, eff_cfg_ext.as_ref());
    let principal = principal_ext.as_ref().and_then(|Extension(p)| p.as_ref());
    if let Err(resp) = require_native_operator_auth(eff_cfg, principal, &headers) {
        return resp;
    }
    let movie = build_native_service_projection(&st, MediaKind::Movie).await;
    let tv = build_native_service_projection(&st, MediaKind::Tv).await;
    let catalog_counts = match st.control.list_library(None).await {
        Ok(items) => {
            let movies = items.iter().filter(|i| i.kind == MediaKind::Movie).count();
            let series = items.iter().filter(|i| i.kind == MediaKind::Tv).count();
            json!({ "movies": movies, "tv": series })
        }
        Err(_) => json!({ "movies": 0, "tv": 0 }),
    };
    Json(json!({
        "movie": movie,
        "tv": tv,
        "catalog": catalog_counts,
    }))
    .into_response()
}

pub(super) async fn native_requests_blocklist_get(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    principal_ext: Option<Extension<Option<AuthPrincipal>>>,
    headers: HeaderMap,
    AxumPath(raw_tmdb_id): AxumPath<String>,
) -> Response {
    let eff_cfg = effective_web_config(&st, eff_cfg_ext.as_ref());
    let principal = principal_ext.as_ref().and_then(|Extension(p)| p.as_ref());
    if let Err(resp) = require_native_any_auth(eff_cfg, principal, &headers) {
        return resp;
    }
    let tmdb_id = match parse_positive_u64(&raw_tmdb_id, "tmdb_id") {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let raw = match st.control.seerr_blocklist_list().await {
        Ok(v) => v,
        Err(e) => return seerr_err_response(&e),
    };
    match raw
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .find(|e| {
            e.get("tmdbId")
                .or_else(|| e.get("tmdb_id"))
                .and_then(Value::as_u64)
                == Some(tmdb_id)
        }) {
        Some(entry) => Json(entry).into_response(),
        None => json_err(StatusCode::NOT_FOUND, "blocklist entry not found"),
    }
}

pub(super) async fn native_requests_rules_evaluate(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    principal_ext: Option<Extension<Option<AuthPrincipal>>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let eff_cfg = effective_web_config(&st, eff_cfg_ext.as_ref());
    let principal = principal_ext.as_ref().and_then(|Extension(p)| p.as_ref());
    if let Err(resp) = require_native_operator_auth(eff_cfg, principal, &headers) {
        return resp;
    }
    if !body.is_object() {
        return json_err(
            StatusCode::BAD_REQUEST,
            "request body must be a JSON object",
        );
    }
    let rules = match st.control.seerr_override_rules_list().await {
        Ok(v) => v.as_array().cloned().unwrap_or_default(),
        Err(e) => return seerr_err_response(&e),
    };
    Json(evaluate_override_rules_json(&rules, &body)).into_response()
}

pub(super) async fn native_requests_watch_data(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    principal_ext: Option<Extension<Option<AuthPrincipal>>>,
    headers: HeaderMap,
    AxumPath(media_id): AxumPath<String>,
) -> Response {
    let eff_cfg = effective_web_config(&st, eff_cfg_ext.as_ref());
    let principal = principal_ext.as_ref().and_then(|Extension(p)| p.as_ref());
    if let Err(resp) = require_native_operator_auth(eff_cfg, principal, &headers) {
        return resp;
    }
    let target = match validate_request_id(&media_id) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    Json(build_native_media_watch_data(&st, target).await).into_response()
}

pub(super) async fn native_requests_media_files_detach(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    principal_ext: Option<Extension<Option<AuthPrincipal>>>,
    headers: HeaderMap,
    AxumPath(media_id): AxumPath<String>,
    Query(raw_pairs): Query<Vec<(String, String)>>,
) -> Response {
    let eff_cfg = effective_web_config(&st, eff_cfg_ext.as_ref());
    let principal = principal_ext.as_ref().and_then(|Extension(p)| p.as_ref());
    if let Err(resp) = require_native_admin_auth(eff_cfg, principal, &headers) {
        return resp;
    }
    let query = match parse_detach_query(&raw_pairs) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let target = match validate_request_id(&media_id) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let principal_key = crate::handlers_transfers::derive_web_principal(eff_cfg, &headers);
    let is_4k_key = match query.is_4k {
        Some(true) => "true",
        Some(false) => "false",
        None => "all",
    };
    let listed_file_ids: Option<Vec<String>> = if !target.bytes().all(|b| b.is_ascii_digit()) {
        match st
            .control
            .native_library_files_list(Some(target), None)
            .await
        {
            Ok(v) => {
                let mut ids: Vec<String> = v
                    .get("files")
                    .or_else(|| v.get("items"))
                    .and_then(Value::as_array)
                    .or_else(|| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|f| match f.get("id") {
                                Some(Value::String(s)) => Some(s.trim().to_string()),
                                Some(Value::Number(n)) => Some(n.to_string()),
                                _ => None,
                            })
                            .filter(|s| !s.is_empty())
                            .collect()
                    })
                    .unwrap_or_default();
                ids.sort();
                ids.dedup();
                Some(ids)
            }
            Err(_) => None,
        }
    } else {
        None
    };
    let files_key = listed_file_ids
        .as_ref()
        .map(|ids| ids.join(","))
        .unwrap_or_default();
    let expected_digest = sha256_hex_parts(&[
        "detach_media_files:v1",
        &principal_key,
        target,
        is_4k_key,
        &files_key,
    ]);
    if query.dry_run {
        let mut resp = (
            StatusCode::OK,
            Json(json!({
                "dry_run": true,
                "confirmation_required": true,
                "action": "detach_catalog_item_files",
                "media_id": target,
                "is_4k": query.is_4k,
                "file_ids": listed_file_ids,
                "review_digest": expected_digest,
                "confirm_token": expected_digest,
            })),
        )
            .into_response();
        resp.headers_mut().insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("private, no-store"),
        );
        return resp;
    }
    let Some(supplied_digest) = query.review_digest.as_deref() else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "preview required: call with dry_run=true first and pass review_digest",
        );
    };
    if SecretString::new(supplied_digest.to_string()) != SecretString::new(expected_digest) {
        return (
            StatusCode::CONFLICT,
            Json(json!({
                "error": "review_digest mismatch; re-preview required",
                "code": "stale_review",
            })),
        )
            .into_response();
    }
    let result = match listed_file_ids {
        Some(ref ids) if !ids.is_empty() => {
            st.control
                .detach_catalog_item_files_reviewed(target, query.is_4k, ids)
                .await
        }
        _ => {
            st.control
                .detach_catalog_item_files(target, query.is_4k)
                .await
        }
    };
    match result {
        Ok(report) => (StatusCode::OK, Json(report)).into_response(),
        Err(e) => map_policy_error_status(&e),
    }
}

// --- 21 Required Seerr v1 compatibility handlers (`enable_seerr_compat`-gated) ---

pub(super) async fn seerr_settings_public(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
) -> Response {
    let eff_cfg = effective_web_config(&st, eff_cfg_ext.as_ref());
    if !eff_cfg.enable_seerr_compat {
        return StatusCode::NOT_FOUND.into_response();
    }
    let cfg = st.control.get_redacted_config().await.ok();
    let app_title = cfg
        .as_ref()
        .and_then(|c| c.pointer("/general/instance_name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Monarr");
    Json(json!({
        "initialized": true,
        "applicationTitle": app_title,
        "applicationUrl": "",
        "hideAvailable": false,
        "localLogin": true,
        "plexLogin": true,
        "mediaServerType": 1,
        "partialRequestsEnabled": true,
        "enableSpecialEpisodes": false,
        "discoverRegion": "",
        "originalLanguage": "",
        "movie4kEnabled": true,
        "series4kEnabled": true,
        "enablePushRegistration": false,
    }))
    .into_response()
}

pub(super) async fn seerr_service_radarr_list(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
) -> Response {
    let eff_cfg = effective_web_config(&st, eff_cfg_ext.as_ref());
    if !eff_cfg.enable_seerr_compat {
        return StatusCode::NOT_FOUND.into_response();
    }
    let proj = build_native_service_projection(&st, MediaKind::Movie).await;
    Json(Value::Array(vec![proj["server"].clone()])).into_response()
}

pub(super) async fn seerr_service_radarr_detail(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    AxumPath(raw_id): AxumPath<String>,
) -> Response {
    let eff_cfg = effective_web_config(&st, eff_cfg_ext.as_ref());
    if !eff_cfg.enable_seerr_compat {
        return StatusCode::NOT_FOUND.into_response();
    }
    let id = match parse_non_negative_u64(&raw_id, "radarrId") {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    if id != 0 {
        return json_err(StatusCode::NOT_FOUND, "radarr service not found");
    }
    Json(build_native_service_projection(&st, MediaKind::Movie).await).into_response()
}

pub(super) async fn seerr_service_sonarr_list(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
) -> Response {
    let eff_cfg = effective_web_config(&st, eff_cfg_ext.as_ref());
    if !eff_cfg.enable_seerr_compat {
        return StatusCode::NOT_FOUND.into_response();
    }
    let proj = build_native_service_projection(&st, MediaKind::Tv).await;
    Json(Value::Array(vec![proj["server"].clone()])).into_response()
}

pub(super) async fn seerr_service_sonarr_detail(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    AxumPath(raw_id): AxumPath<String>,
) -> Response {
    let eff_cfg = effective_web_config(&st, eff_cfg_ext.as_ref());
    if !eff_cfg.enable_seerr_compat {
        return StatusCode::NOT_FOUND.into_response();
    }
    let id = match parse_non_negative_u64(&raw_id, "sonarrId") {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    if id != 0 {
        return json_err(StatusCode::NOT_FOUND, "sonarr service not found");
    }
    Json(build_native_service_projection(&st, MediaKind::Tv).await).into_response()
}

pub(super) async fn seerr_service_sonarr_lookup(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    AxumPath(raw_tmdb_id): AxumPath<String>,
) -> Response {
    let eff_cfg = effective_web_config(&st, eff_cfg_ext.as_ref());
    if !eff_cfg.enable_seerr_compat {
        return StatusCode::NOT_FOUND.into_response();
    }
    let tmdb_id = match parse_positive_u64(&raw_tmdb_id, "tmdbId") {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let mut results: Vec<Value> = Vec::new();
    if let Ok(items) = st.control.list_library(Some(MediaKind::Tv)).await {
        for item in items {
            let matches_tmdb = item
                .external_id
                .as_deref()
                .and_then(|s| s.trim().strip_prefix("tmdb:"))
                .and_then(|d| d.parse::<u64>().ok())
                == Some(tmdb_id)
                || item.metadata_json.get("tmdb_id").and_then(Value::as_u64) == Some(tmdb_id);
            if matches_tmdb {
                let tvdb_id = item
                    .metadata_json
                    .get("tvdb_id")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                results.push(json!({
                    "title": item.title,
                    "tvdbId": tvdb_id,
                    "tmdbId": tmdb_id,
                    "year": item.year.unwrap_or(0),
                    "monitored": item.monitored,
                    "status": item.status,
                }));
            }
        }
    }
    if results.is_empty() {
        if let Ok(detail) = st
            .control
            .submit_request(json!({
                "__discover": {
                    "mode": "detail",
                    "kind": "tv",
                    "tmdb_id": tmdb_id,
                }
            }))
            .await
        {
            if let Some(title) = detail
                .get("name")
                .or_else(|| detail.get("title"))
                .and_then(Value::as_str)
            {
                let tvdb_id = detail
                    .get("tvdb_id")
                    .or_else(|| detail.pointer("/external_ids/tvdb_id"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                results.push(json!({
                    "title": title,
                    "tvdbId": tvdb_id,
                    "tmdbId": tmdb_id,
                    "monitored": false,
                    "seasons": detail.get("seasons").cloned().unwrap_or_else(|| json!([])),
                }));
            }
        }
    }
    Json(Value::Array(results)).into_response()
}

pub(super) async fn seerr_blocklist_get(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    principal_ext: Option<Extension<Option<AuthPrincipal>>>,
    headers: HeaderMap,
    AxumPath(raw_tmdb_id): AxumPath<String>,
) -> Response {
    let eff_cfg = effective_web_config(&st, eff_cfg_ext.as_ref());
    if !eff_cfg.enable_seerr_compat {
        return StatusCode::NOT_FOUND.into_response();
    }
    let principal = principal_ext.as_ref().and_then(|Extension(p)| p.as_ref());
    if let Err(resp) = require_seerr_decision_admin(eff_cfg, principal, &headers) {
        return resp;
    }
    let tmdb_id = match parse_positive_u64(&raw_tmdb_id, "tmdbId") {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let raw = match st.control.seerr_blocklist_list().await {
        Ok(v) => v,
        Err(e) => return seerr_err_response(&e),
    };
    match raw
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .find(|e| {
            e.get("tmdbId")
                .or_else(|| e.get("tmdb_id"))
                .and_then(Value::as_u64)
                == Some(tmdb_id)
        }) {
        Some(entry) => Json(entry).into_response(),
        None => json_err(StatusCode::NOT_FOUND, "blocklist entry not found"),
    }
}

pub(super) async fn seerr_blocklist_collection_add(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    principal_ext: Option<Extension<Option<AuthPrincipal>>>,
    headers: HeaderMap,
    AxumPath(raw_collection_id): AxumPath<String>,
    body: Bytes,
) -> Response {
    let eff_cfg = effective_web_config(&st, eff_cfg_ext.as_ref());
    if !eff_cfg.enable_seerr_compat {
        return StatusCode::NOT_FOUND.into_response();
    }
    let principal = principal_ext.as_ref().and_then(|Extension(p)| p.as_ref());
    if let Err(resp) = require_seerr_decision_admin(eff_cfg, principal, &headers) {
        return resp;
    }
    let collection_id = match parse_positive_u64(&raw_collection_id, "collectionId") {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let parsed_body = match parse_optional_json_body(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let mut part_ids: Vec<(u64, String)> = Vec::new();
    if let Some(parts) = parsed_body
        .get("parts")
        .or_else(|| parsed_body.get("movieIds"))
        .and_then(Value::as_array)
    {
        for p in parts {
            if let Some(id) = p.as_u64().filter(|&n| n > 0) {
                part_ids.push((id, format!("collection:{collection_id}:tmdb:{id}")));
            } else if let Some(id) = p
                .get("id")
                .or_else(|| p.get("tmdbId"))
                .and_then(Value::as_u64)
                .filter(|&n| n > 0)
            {
                let t = p
                    .get("title")
                    .and_then(Value::as_str)
                    .map(|s| format!("collection:{collection_id}:{s}"))
                    .unwrap_or_else(|| format!("collection:{collection_id}:tmdb:{id}"));
                part_ids.push((id, t));
            }
        }
    }
    if part_ids.is_empty() {
        if let Ok(col) = st
            .control
            .submit_request(json!({
                "__discover": {
                    "mode": "collection",
                    "tmdb_id": collection_id,
                }
            }))
            .await
        {
            if let Some(parts) = col.get("parts").and_then(Value::as_array) {
                for p in parts {
                    if let Some(id) = p.get("id").and_then(Value::as_u64).filter(|&n| n > 0) {
                        let t = p
                            .get("title")
                            .and_then(Value::as_str)
                            .map(|s| format!("collection:{collection_id}:{s}"))
                            .unwrap_or_else(|| format!("collection:{collection_id}:tmdb:{id}"));
                        part_ids.push((id, t));
                    }
                }
            }
        }
    }
    if part_ids.is_empty() {
        part_ids.push((collection_id, format!("collection:{collection_id}")));
    }

    let mut added: Vec<Value> = Vec::with_capacity(part_ids.len());
    let uid = principal.and_then(|p| p.user_id.clone());
    for (tid, title) in part_ids {
        let mut entry = json!({
            "tmdbId": tid,
            "mediaType": "movie",
            "title": title,
        });
        if let Some(ref u) = uid {
            entry["userId"] = json!(u);
        }
        match st.control.seerr_blocklist_add(entry).await {
            Ok(v) => added.push(v),
            Err(e) => return seerr_err_response(&e),
        }
    }
    (
        StatusCode::CREATED,
        Json(json!({
            "collectionId": collection_id,
            "added": added,
        })),
    )
        .into_response()
}

pub(super) async fn seerr_blocklist_collection_delete(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    principal_ext: Option<Extension<Option<AuthPrincipal>>>,
    headers: HeaderMap,
    AxumPath(raw_collection_id): AxumPath<String>,
) -> Response {
    let eff_cfg = effective_web_config(&st, eff_cfg_ext.as_ref());
    if !eff_cfg.enable_seerr_compat {
        return StatusCode::NOT_FOUND.into_response();
    }
    let principal = principal_ext.as_ref().and_then(|Extension(p)| p.as_ref());
    if let Err(resp) = require_seerr_decision_admin(eff_cfg, principal, &headers) {
        return resp;
    }
    let collection_id = match parse_positive_u64(&raw_collection_id, "collectionId") {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let raw = match st.control.seerr_blocklist_list().await {
        Ok(v) => v,
        Err(e) => return seerr_err_response(&e),
    };
    let tag_exact = format!("collection:{collection_id}");
    let tag_prefix = format!("collection:{collection_id}:");
    let matching_ids: Vec<u64> = raw
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|e| {
            let tid = e
                .get("tmdbId")
                .or_else(|| e.get("tmdb_id"))
                .and_then(Value::as_u64)?;
            let title = e.get("title").and_then(Value::as_str).unwrap_or("");
            if title == tag_exact || title.starts_with(&tag_prefix) {
                Some(tid)
            } else {
                None
            }
        })
        .collect();
    if matching_ids.is_empty() {
        return json_err(
            StatusCode::NOT_FOUND,
            "collection blocklist entry not found",
        );
    }
    for tid in matching_ids {
        if let Err(e) = st
            .control
            .seerr_blocklist_remove(tid, Some(MediaKind::Movie))
            .await
        {
            return seerr_err_response(&e);
        }
    }
    StatusCode::NO_CONTENT.into_response()
}

pub(super) async fn seerr_override_rule_advanced_request(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    principal_ext: Option<Extension<Option<AuthPrincipal>>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let eff_cfg = effective_web_config(&st, eff_cfg_ext.as_ref());
    if !eff_cfg.enable_seerr_compat {
        return StatusCode::NOT_FOUND.into_response();
    }
    let principal = principal_ext.as_ref().and_then(|Extension(p)| p.as_ref());
    if !is_privileged_actor(eff_cfg, principal, &headers, PERM_MANAGE_REQUESTS_BIT) {
        return json_err(
            StatusCode::FORBIDDEN,
            "forbidden: admin or manager role required",
        );
    }
    if !body.is_object() {
        return json_err(
            StatusCode::BAD_REQUEST,
            "request body must be a JSON object",
        );
    }
    let rules = match st.control.seerr_override_rules_list().await {
        Ok(v) => v.as_array().cloned().unwrap_or_default(),
        Err(e) => return seerr_err_response(&e),
    };
    Json(evaluate_override_rules_json(&rules, &body)).into_response()
}

pub(super) async fn seerr_media_watch_data(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    principal_ext: Option<Extension<Option<AuthPrincipal>>>,
    headers: HeaderMap,
    AxumPath(media_id): AxumPath<String>,
) -> Response {
    let eff_cfg = effective_web_config(&st, eff_cfg_ext.as_ref());
    if !eff_cfg.enable_seerr_compat {
        return StatusCode::NOT_FOUND.into_response();
    }
    let principal = principal_ext.as_ref().and_then(|Extension(p)| p.as_ref());
    if let Err(resp) = require_seerr_decision_admin(eff_cfg, principal, &headers) {
        return resp;
    }
    let target = match validate_request_id(&media_id) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    Json(build_native_media_watch_data(&st, target).await).into_response()
}

pub(super) async fn seerr_user_watch_data(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    principal_ext: Option<Extension<Option<AuthPrincipal>>>,
    headers: HeaderMap,
    AxumPath(user_id): AxumPath<String>,
) -> Response {
    let eff_cfg = effective_web_config(&st, eff_cfg_ext.as_ref());
    if !eff_cfg.enable_seerr_compat {
        return StatusCode::NOT_FOUND.into_response();
    }
    let principal = principal_ext.as_ref().and_then(|Extension(p)| p.as_ref());
    let target = match resolve_seerr_user_id(&st, eff_cfg, principal, &headers, &user_id).await {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    if let Err(resp) =
        resolve_user_scope_actor(&st, eff_cfg, principal, &headers, &target, UserScope::Read).await
    {
        return resp;
    }
    let history = st
        .control
        .activity_history(None, 200)
        .await
        .ok()
        .and_then(|v| {
            v.as_array().cloned().or_else(|| {
                v.get("events")
                    .or_else(|| v.get("items"))
                    .or_else(|| v.get("history"))
                    .and_then(Value::as_array)
                    .cloned()
            })
        })
        .unwrap_or_default();

    let mut recently_watched: Vec<Value> = Vec::new();
    for ev in history {
        let uid_match = ev.get("user_id").and_then(Value::as_str) == Some(target.as_str());
        let kind = ev
            .get("event_type")
            .or_else(|| ev.get("kind"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        if uid_match && (kind.contains("play") || kind.contains("watch") || kind.contains("stop")) {
            recently_watched.push(json!({
                "id": ev.get("catalog_item_id").or_else(|| ev.get("id")).cloned().unwrap_or(Value::Null),
                "title": ev.get("title").cloned().unwrap_or(json!("")),
                "mediaType": ev.get("media_kind").or_else(|| ev.get("mediaType")).cloned().unwrap_or(json!("movie")),
                "watchedAt": ev.get("timestamp").or_else(|| ev.get("created_at")).cloned().unwrap_or(Value::Null),
            }));
        }
    }
    Json(json!({
        "playCount": recently_watched.len(),
        "recentlyWatched": recently_watched,
    }))
    .into_response()
}

pub(super) async fn seerr_tv_season_detail(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    AxumPath((raw_tv_id, raw_season)): AxumPath<(String, String)>,
) -> Response {
    let eff_cfg = effective_web_config(&st, eff_cfg_ext.as_ref());
    if !eff_cfg.enable_seerr_compat {
        return StatusCode::NOT_FOUND.into_response();
    }
    let tv_id = match parse_positive_u64(&raw_tv_id, "tvId") {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let season_number = match parse_non_negative_u64(&raw_season, "seasonNumber") {
        Ok(n) => n,
        Err(resp) => return resp,
    };
    match st
        .control
        .submit_request(json!({
            "__discover": {
                "mode": "season",
                "kind": "tv",
                "tmdb_id": tv_id,
                "season_number": season_number,
            }
        }))
        .await
    {
        Ok(v) if v.get("episodes").is_some() || v.get("seasonNumber").is_some() => {
            Json(v).into_response()
        }
        Ok(_) | Err(_) => match st
            .control
            .submit_request(json!({
                "__discover": {
                    "mode": "detail",
                    "kind": "tv",
                    "tmdb_id": tv_id,
                }
            }))
            .await
        {
            Ok(detail) => {
                let season_meta = detail
                    .get("seasons")
                    .and_then(Value::as_array)
                    .and_then(|arr| {
                        arr.iter().find(|s| {
                            s.get("season_number")
                                .or_else(|| s.get("seasonNumber"))
                                .and_then(Value::as_u64)
                                == Some(season_number)
                        })
                    })
                    .cloned();
                let name = season_meta
                    .as_ref()
                    .and_then(|s| s.get("name"))
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned)
                    .unwrap_or_else(|| format!("Season {season_number}"));
                let episode_count = season_meta
                    .as_ref()
                    .and_then(|s| s.get("episode_count").or_else(|| s.get("episodeCount")))
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                Json(json!({
                    "id": season_meta.as_ref().and_then(|s| s.get("id")).cloned().unwrap_or_else(|| json!(season_number)),
                    "seasonNumber": season_number,
                    "name": name,
                    "overview": season_meta.as_ref().and_then(|s| s.get("overview")).cloned().unwrap_or(json!("")),
                    "posterPath": season_meta.as_ref().and_then(|s| s.get("poster_path")).cloned().unwrap_or(Value::Null),
                    "episodeCount": episode_count,
                    "episodes": [],
                }))
                .into_response()
            }
            Err(e) => seerr_err_response(&e),
        },
    }
}

pub(super) async fn seerr_collection_detail(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    AxumPath(raw_collection_id): AxumPath<String>,
) -> Response {
    let eff_cfg = effective_web_config(&st, eff_cfg_ext.as_ref());
    if !eff_cfg.enable_seerr_compat {
        return StatusCode::NOT_FOUND.into_response();
    }
    let collection_id = match parse_positive_u64(&raw_collection_id, "collectionId") {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let raw = match st
        .control
        .submit_request(json!({
            "__discover": {
                "mode": "collection",
                "tmdb_id": collection_id,
            }
        }))
        .await
    {
        Ok(v) => v,
        Err(e) => return seerr_err_response(&e),
    };
    let mut parts = raw
        .get("parts")
        .or_else(|| raw.get("results"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut page_wrapper = json!({ "results": parts });
    enrich_discover_media_info(&st, &mut page_wrapper).await;
    parts = page_wrapper["results"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    Json(json!({
        "id": raw.get("id").and_then(Value::as_u64).unwrap_or(collection_id),
        "name": raw.get("name").or_else(|| raw.get("title")).cloned().unwrap_or_else(|| json!(format!("Collection {collection_id}"))),
        "overview": raw.get("overview").cloned().unwrap_or(json!("")),
        "posterPath": raw.get("poster_path").or_else(|| raw.get("posterPath")).cloned().unwrap_or(Value::Null),
        "backdropPath": raw.get("backdrop_path").or_else(|| raw.get("backdropPath")).cloned().unwrap_or(Value::Null),
        "parts": parts,
    }))
    .into_response()
}

pub(super) async fn seerr_person_detail(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    AxumPath(raw_person_id): AxumPath<String>,
) -> Response {
    let eff_cfg = effective_web_config(&st, eff_cfg_ext.as_ref());
    if !eff_cfg.enable_seerr_compat {
        return StatusCode::NOT_FOUND.into_response();
    }
    let person_id = match parse_positive_u64(&raw_person_id, "personId") {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    match st
        .control
        .submit_request(json!({
            "__discover": {
                "mode": "person",
                "tmdb_id": person_id,
            }
        }))
        .await
    {
        Ok(raw) => Json(json!({
            "id": raw.get("id").and_then(Value::as_u64).unwrap_or(person_id),
            "name": raw.get("name").cloned().unwrap_or_else(|| json!("")),
            "biography": raw.get("biography").cloned().unwrap_or(json!("")),
            "birthday": raw.get("birthday").cloned().unwrap_or(Value::Null),
            "deathday": raw.get("deathday").cloned().unwrap_or(Value::Null),
            "placeOfBirth": raw.get("place_of_birth").or_else(|| raw.get("placeOfBirth")).cloned().unwrap_or(Value::Null),
            "knownForDepartment": raw.get("known_for_department").or_else(|| raw.get("knownForDepartment")).cloned().unwrap_or(Value::Null),
            "profilePath": raw.get("profile_path").or_else(|| raw.get("profilePath")).cloned().unwrap_or(Value::Null),
        }))
        .into_response(),
        Err(e) => seerr_err_response(&e),
    }
}

pub(super) async fn seerr_person_combined_credits(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    AxumPath(raw_person_id): AxumPath<String>,
) -> Response {
    let eff_cfg = effective_web_config(&st, eff_cfg_ext.as_ref());
    if !eff_cfg.enable_seerr_compat {
        return StatusCode::NOT_FOUND.into_response();
    }
    let person_id = match parse_positive_u64(&raw_person_id, "personId") {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    match st
        .control
        .submit_request(json!({
            "__discover": {
                "mode": "person_credits",
                "tmdb_id": person_id,
            }
        }))
        .await
    {
        Ok(raw) => {
            let cast = raw
                .get("cast")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let crew = raw
                .get("crew")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            Json(json!({
                "id": raw.get("id").and_then(Value::as_u64).unwrap_or(person_id),
                "cast": cast,
                "crew": crew,
            }))
            .into_response()
        }
        Err(e) => seerr_err_response(&e),
    }
}

pub(super) async fn seerr_media_file_delete(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    principal_ext: Option<Extension<Option<AuthPrincipal>>>,
    headers: HeaderMap,
    AxumPath(media_id): AxumPath<String>,
    Query(raw_pairs): Query<Vec<(String, String)>>,
) -> Response {
    let eff_cfg = effective_web_config(&st, eff_cfg_ext.as_ref());
    if !eff_cfg.enable_seerr_compat {
        return StatusCode::NOT_FOUND.into_response();
    }
    let principal = principal_ext.as_ref().and_then(|Extension(p)| p.as_ref());
    if let Err(resp) = require_seerr_decision_admin(eff_cfg, principal, &headers) {
        return resp;
    }
    let is_4k = match parse_detach_query(&raw_pairs) {
        Ok(q) => q.is_4k,
        Err(resp) => return resp,
    };
    let target = match validate_request_id(&media_id) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    match st.control.detach_catalog_item_files(target, is_4k).await {
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => map_policy_error_status(&e),
    }
}

/// Server-scoped Jellyfin authentication endpoint (`POST /api/v1/auth/jellyfin`).
pub(super) async fn seerr_auth_jellyfin(
    State(st): State<WebAppState>,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    ip_limiter: Option<Extension<Arc<AuthIpLimiter>>>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let eff_cfg = effective_web_config(&st, eff_cfg_ext.as_ref());
    if !eff_cfg.enable_seerr_compat {
        return StatusCode::NOT_FOUND.into_response();
    }
    let raw_sa = connect_info.map(|Extension(ConnectInfo(sa))| sa);
    let peer_ip = resolve_request_client_ip(raw_sa, &headers, eff_cfg.trusted_proxy_hops);
    if !check_auth_ip_rate_limit(ip_limiter.as_ref().map(|Extension(l)| l.as_ref()), peer_ip) {
        return json_err(
            StatusCode::TOO_MANY_REQUESTS,
            "too many authentication attempts; try again later",
        );
    }
    let username = body
        .get("username")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let password = body.get("password").and_then(Value::as_str).unwrap_or("");
    if username.is_empty()
        || username.len() > 128
        || username.chars().any(char::is_control)
        || password.is_empty()
        || password.len() > 1024
        || password.chars().any(char::is_control)
    {
        return json_err(
            StatusCode::BAD_REQUEST,
            "valid 'username' and 'password' are required",
        );
    }

    let mut payload = json!({
        "__action": "authenticate_jellyfin",
        "username": username,
        "password": password,
    });
    if let Some(obj) = payload.as_object_mut() {
        for key in ["hostname", "serverUrl", "serverId", "serverInstance"] {
            if let Some(v) = body.get(key).filter(|v| !v.is_null()) {
                obj.insert(key.to_string(), v.clone());
            }
        }
    }

    match st.control.seerr_authenticate_plex(payload).await {
        Ok(v) => {
            let mut resp_headers = HeaderMap::new();
            let Some(issued_tok) = v
                .get("token")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| is_safe_session_cookie_token(s))
            else {
                return json_err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "authentication session token missing or invalid",
                );
            };
            let ttl_secs = u64::from(eff_cfg.session_ttl_days.max(1)) * 86_400;
            let cookie_val = build_session_cookie_header(
                issued_tok,
                ttl_secs,
                is_request_secure_for_cfg(&headers, eff_cfg, raw_sa.map(|sa| sa.ip())),
            );
            if let Ok(hv) = HeaderValue::from_str(&cookie_val) {
                resp_headers.insert(header::SET_COOKIE, hv);
            }
            resp_headers.insert(
                header::CACHE_CONTROL,
                HeaderValue::from_static("private, no-store"),
            );
            (StatusCode::OK, resp_headers, Json(project_seerr_user(&v))).into_response()
        }
        Err(MonarrError::Policy(_)) | Err(MonarrError::NotFound(_)) => {
            json_err(StatusCode::UNAUTHORIZED, "invalid jellyfin credentials")
        }
        Err(e) => seerr_err_response(&e),
    }
}

async fn handle_user_external_import(
    st: &WebAppState,
    eff_cfg: &crate::WebConfig,
    principal: Option<&AuthPrincipal>,
    headers: &HeaderMap,
    section: &str,
    body_bytes: Bytes,
) -> Response {
    if !eff_cfg.enable_seerr_compat {
        return StatusCode::NOT_FOUND.into_response();
    }
    if let Err(resp) = require_user_manager(eff_cfg, principal, headers) {
        return resp;
    }
    let payload = match parse_optional_json_body(&body_bytes) {
        Ok(v) if v.is_object() => v,
        Ok(_) => {
            return json_err(
                StatusCode::BAD_REQUEST,
                "request body must be a JSON object",
            );
        }
        Err(resp) => return resp,
    };
    match st
        .control
        .seerr_user_settings_update("__import__", section, payload, true)
        .await
    {
        Ok(v) => {
            let users: Vec<Value> = v
                .get("users")
                .and_then(Value::as_array)
                .map(|arr| arr.iter().map(project_seerr_user).collect())
                .unwrap_or_default();
            let mut resp = (
                StatusCode::CREATED,
                Json(json!({
                    "imported": v.get("imported").and_then(Value::as_u64).unwrap_or(users.len() as u64),
                    "skipped": v.get("skipped").and_then(Value::as_u64).unwrap_or(0),
                    "users": users,
                })),
            )
                .into_response();
            resp.headers_mut().insert(
                header::CACHE_CONTROL,
                HeaderValue::from_static("private, no-store"),
            );
            resp
        }
        Err(e) => map_policy_error_status(&e),
    }
}

pub(super) async fn seerr_users_import_from_plex(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    principal_ext: Option<Extension<Option<AuthPrincipal>>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let eff_cfg = effective_web_config(&st, eff_cfg_ext.as_ref());
    let principal = principal_ext.as_ref().and_then(|Extension(p)| p.as_ref());
    handle_user_external_import(&st, eff_cfg, principal, &headers, "import_from_plex", body).await
}

pub(super) async fn seerr_users_import_from_jellyfin(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    principal_ext: Option<Extension<Option<AuthPrincipal>>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let eff_cfg = effective_web_config(&st, eff_cfg_ext.as_ref());
    let principal = principal_ext.as_ref().and_then(|Extension(p)| p.as_ref());
    handle_user_external_import(
        &st,
        eff_cfg,
        principal,
        &headers,
        "import_from_jellyfin",
        body,
    )
    .await
}

async fn handle_user_linked_account_post(
    st: &WebAppState,
    eff_cfg: &crate::WebConfig,
    principal: Option<&AuthPrincipal>,
    headers: &HeaderMap,
    user_id: &str,
    section: &str,
    body: Value,
) -> Response {
    if !eff_cfg.enable_seerr_compat {
        return StatusCode::NOT_FOUND.into_response();
    }
    let target = match resolve_seerr_user_id(st, eff_cfg, principal, headers, user_id).await {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let actor = match resolve_user_scope_actor(
        st,
        eff_cfg,
        principal,
        headers,
        &target,
        UserScope::LinkedAccount,
    )
    .await
    {
        Ok(a) => a,
        Err(resp) => return resp,
    };
    if !body.is_object() {
        return json_err(
            StatusCode::BAD_REQUEST,
            "request body must be a JSON object",
        );
    }
    match update_user_settings(st, &actor, &target, section, body).await {
        Ok(v) => {
            let mut resp = (StatusCode::OK, Json(v)).into_response();
            resp.headers_mut().insert(
                header::CACHE_CONTROL,
                HeaderValue::from_static("private, no-store"),
            );
            resp
        }
        Err(e) => map_policy_error_status(&e),
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_user_linked_account_delete(
    st: &WebAppState,
    eff_cfg: &crate::WebConfig,
    principal: Option<&AuthPrincipal>,
    headers: &HeaderMap,
    user_id: &str,
    section: &str,
    raw_pairs: Vec<(String, String)>,
    body_bytes: Bytes,
) -> Response {
    if !eff_cfg.enable_seerr_compat {
        return StatusCode::NOT_FOUND.into_response();
    }
    let target = match resolve_seerr_user_id(st, eff_cfg, principal, headers, user_id).await {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let actor = match resolve_user_scope_actor(
        st,
        eff_cfg,
        principal,
        headers,
        &target,
        UserScope::LinkedAccount,
    )
    .await
    {
        Ok(a) => a,
        Err(resp) => return resp,
    };
    let mut payload = match parse_optional_json_body(&body_bytes) {
        Ok(Value::Object(m)) => Value::Object(m),
        Ok(_) => {
            return json_err(
                StatusCode::BAD_REQUEST,
                "request body must be a JSON object",
            );
        }
        Err(resp) => return resp,
    };
    if let Some(obj) = payload.as_object_mut() {
        for (k, v) in raw_pairs {
            if matches!(
                k.as_str(),
                "serverId"
                    | "serverInstance"
                    | "server_instance"
                    | "remoteUserId"
                    | "remote_user_id"
                    | "externalUserId"
            ) && !v.trim().is_empty()
            {
                obj.insert(k, json!(v.trim()));
            }
        }
    }
    match update_user_settings(st, &actor, &target, section, payload).await {
        Ok(_) => {
            let mut resp = StatusCode::NO_CONTENT.into_response();
            resp.headers_mut().insert(
                header::CACHE_CONTROL,
                HeaderValue::from_static("private, no-store"),
            );
            resp
        }
        Err(e) => map_policy_error_status(&e),
    }
}

pub(super) async fn seerr_user_linked_plex_post(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    principal_ext: Option<Extension<Option<AuthPrincipal>>>,
    headers: HeaderMap,
    AxumPath(user_id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    let eff_cfg = effective_web_config(&st, eff_cfg_ext.as_ref());
    let principal = principal_ext.as_ref().and_then(|Extension(p)| p.as_ref());
    handle_user_linked_account_post(
        &st,
        eff_cfg,
        principal,
        &headers,
        &user_id,
        "linked_accounts_plex_link",
        body,
    )
    .await
}

pub(super) async fn seerr_user_linked_plex_delete(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    principal_ext: Option<Extension<Option<AuthPrincipal>>>,
    headers: HeaderMap,
    AxumPath(user_id): AxumPath<String>,
    Query(raw_pairs): Query<Vec<(String, String)>>,
    body: Bytes,
) -> Response {
    let eff_cfg = effective_web_config(&st, eff_cfg_ext.as_ref());
    let principal = principal_ext.as_ref().and_then(|Extension(p)| p.as_ref());
    handle_user_linked_account_delete(
        &st,
        eff_cfg,
        principal,
        &headers,
        &user_id,
        "linked_accounts_plex_unlink",
        raw_pairs,
        body,
    )
    .await
}

pub(super) async fn seerr_user_linked_jellyfin_post(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    principal_ext: Option<Extension<Option<AuthPrincipal>>>,
    headers: HeaderMap,
    AxumPath(user_id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    let eff_cfg = effective_web_config(&st, eff_cfg_ext.as_ref());
    let principal = principal_ext.as_ref().and_then(|Extension(p)| p.as_ref());
    handle_user_linked_account_post(
        &st,
        eff_cfg,
        principal,
        &headers,
        &user_id,
        "linked_accounts_jellyfin_link",
        body,
    )
    .await
}

pub(super) async fn seerr_user_linked_jellyfin_delete(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    principal_ext: Option<Extension<Option<AuthPrincipal>>>,
    headers: HeaderMap,
    AxumPath(user_id): AxumPath<String>,
    Query(raw_pairs): Query<Vec<(String, String)>>,
    body: Bytes,
) -> Response {
    let eff_cfg = effective_web_config(&st, eff_cfg_ext.as_ref());
    let principal = principal_ext.as_ref().and_then(|Extension(p)| p.as_ref());
    handle_user_linked_account_delete(
        &st,
        eff_cfg,
        principal,
        &headers,
        &user_id,
        "linked_accounts_jellyfin_unlink",
        raw_pairs,
        body,
    )
    .await
}
