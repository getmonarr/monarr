//! Admin-only HTTP surface for Monarr Mycelium (`ModuleId::Swarm`).
//!
//! Security invariants:
//! - Fail-closed admin-only on every `/api/v1/swarm/*` endpoint via middleware AND
//!   defense-in-depth handler checks (`403 Forbidden` for non-admin `/requests` sessions).
//! - Returns `503 Service Unavailable` when `ModuleId::Swarm` is disabled or not compiled.
//! - All mutating POST routes follow strict 2-phase confirmation (`dry_run` preview issues an
//!   ephemeral HMAC-SHA256 `confirm_token` bound to `(action, actor, canonical_payload_digest, exp)`).
//! - Zero exact seat numbers, founder flags, or root secret identifiers are ever emitted.

use crate::auth::{extract_bearer_token, extract_session_cookie, AuthPrincipal};
use crate::{json_err, monarr_err_response, EffectiveWebConfig, WebAppState};
use axum::extract::{Extension, Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use monarr_core::{ModuleId, MonarrError, SecretString};
use monarr_kernel::control::SwarmMutation;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use uuid::Uuid;

const CONFIRM_TTL_SECS: i64 = 300;
const MAX_USED_NONCES: usize = 2048;

fn confirm_secret() -> &'static [u8; 32] {
    static KEY: OnceLock<[u8; 32]> = OnceLock::new();
    KEY.get_or_init(|| {
        let mut h = Sha256::new();
        h.update(b"monarr.swarm.confirm_token.v1");
        for _ in 0..3 {
            h.update(Uuid::new_v4().as_bytes());
        }
        h.finalize().into()
    })
}

fn used_confirm_tokens() -> &'static Mutex<HashMap<String, i64>> {
    static USED: OnceLock<Mutex<HashMap<String, i64>>> = OnceLock::new();
    USED.get_or_init(|| Mutex::new(HashMap::new()))
}

fn hmac_sha256(key: &[u8; 32], msg: &[u8]) -> [u8; 32] {
    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for i in 0..32 {
        ipad[i] ^= key[i];
        opad[i] ^= key[i];
    }
    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(msg);
    let inner_digest = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_digest);
    outer.finalize().into()
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn canonicalize_json(val: &Value) -> Value {
    match val {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let mut out = Map::new();
            for k in keys {
                out.insert(k.clone(), canonicalize_json(&map[k]));
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(canonicalize_json).collect()),
        other => other.clone(),
    }
}

fn payload_digest_hex(payload: &Value) -> String {
    let mut stripped = payload.clone();
    if let Value::Object(ref mut obj) = stripped {
        obj.remove("dry_run");
        obj.remove("confirm_token");
    }
    let canon = canonicalize_json(&stripped);
    let bytes = serde_json::to_vec(&canon).unwrap_or_default();
    hex::encode(Sha256::digest(bytes))
}

fn sign_confirm_token(action: &str, actor: &str, digest_hex: &str, exp_secs: i64) -> String {
    let msg = format!("{action}\n{actor}\n{digest_hex}\n{exp_secs}");
    let mac = hmac_sha256(confirm_secret(), msg.as_bytes());
    format!("{exp_secs}.{}", hex::encode(mac))
}

fn verify_and_consume_confirm_token(
    action: &str,
    actor: &str,
    digest_hex: &str,
    token: &str,
) -> Result<(), &'static str> {
    let Some((exp_str, mac_hex)) = token.trim().split_once('.') else {
        return Err("invalid confirm_token format");
    };
    let exp_secs = exp_str
        .parse::<i64>()
        .map_err(|_| "invalid confirm_token expiry")?;
    let now = chrono::Utc::now().timestamp();
    if exp_secs < now {
        return Err("confirm_token expired; re-run dry_run preview");
    }
    let expected = sign_confirm_token(action, actor, digest_hex, exp_secs);
    let expected_mac = expected.split_once('.').map(|(_, m)| m).unwrap_or("");
    if !ct_eq(mac_hex.as_bytes(), expected_mac.as_bytes()) {
        return Err("confirm_token signature mismatch for action, actor, or payload");
    }
    let mut used = used_confirm_tokens()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    used.retain(|_, exp| *exp >= now);
    // Key the cache by the canonical signed value, independent of whitespace or expiry padding.
    let key = expected;
    if used.contains_key(&key) {
        return Err("confirm_token already consumed; re-run dry_run preview");
    }
    if used.len() >= MAX_USED_NONCES {
        return Err("confirm_token replay cache saturated; retry after expiry");
    }
    used.insert(key, exp_secs);
    Ok(())
}

fn redact_swarm_tokens_in_value(val: &mut Value) {
    match val {
        Value::String(s) => {
            let low = s.to_ascii_lowercase();
            if low.contains("scap1.") || low.contains("svch1.") || low.contains("cap1.") {
                *s = "[REDACTED_SWARM_TOKEN]".to_string();
            }
        }
        Value::Array(arr) => {
            for item in arr {
                redact_swarm_tokens_in_value(item);
            }
        }
        Value::Object(map) => {
            for v in map.values_mut() {
                redact_swarm_tokens_in_value(v);
            }
        }
        _ => {}
    }
}

fn swarm_err_response(err: &MonarrError) -> Response {
    if err.is_module_unavailable() {
        return json_err(StatusCode::SERVICE_UNAVAILABLE, err.to_string());
    }
    monarr_err_response(err)
}

// Use the stable authenticated subject for consent, never a display name.
// Session and shared administrator credentials have disjoint identities.
fn session_actor(id: Option<&str>) -> std::result::Result<String, Response> {
    let id = id
        .map(str::trim)
        .filter(|id| !id.is_empty() && !id.chars().any(char::is_control))
        .ok_or_else(|| {
            json_err(
                StatusCode::FORBIDDEN,
                "Mycelium requires an identified administrator",
            )
        })?;
    Ok(format!("web:swarm:session:{id}"))
}

async fn resolve_swarm_admin_actor(
    st: &WebAppState,
    eff_cfg: &crate::WebConfig,
    headers: &HeaderMap,
    principal: Option<&AuthPrincipal>,
) -> std::result::Result<String, Response> {
    if let Some(p) = principal {
        if !p.is_admin || !matches!(p.kind.as_str(), "session" | "admin_token") {
            return Err(json_err(
                StatusCode::FORBIDDEN,
                "forbidden: admin role required for Mycelium endpoints",
            ));
        }
        if p.kind == "session" {
            return session_actor(p.user_id.as_deref());
        }
        // Setup on loopback can also grant an admin-shaped principal. Only
        // a verified bearer credential identifies a token operator here.
    }

    let bearer = extract_bearer_token(headers);
    let cookie = extract_session_cookie(headers);
    if let (Some(tok), Some(expected)) = (bearer.as_deref(), eff_cfg.auth_token.as_ref()) {
        if !expected.is_empty() && SecretString::new(tok.to_string()) == *expected {
            return Ok(monarr_core::principal_from_secret("web:swarm:token", tok));
        }
    }
    if principal.is_some() {
        return Err(json_err(StatusCode::UNAUTHORIZED, "unauthorized"));
    }
    if let Some(tok) = cookie.as_deref().or(bearer.as_deref()) {
        match st.control.seerr_validate_session(tok).await {
            Ok(val) if val.get("valid").and_then(Value::as_bool).unwrap_or(false) => {
                let role = val
                    .get("user")
                    .and_then(|u| u.get("role"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if !role.eq_ignore_ascii_case("admin") {
                    return Err(json_err(
                        StatusCode::FORBIDDEN,
                        "forbidden: admin role required for Mycelium endpoints",
                    ));
                }
                let uid = val
                    .get("user")
                    .and_then(|u| u.get("id"))
                    .and_then(Value::as_str);
                return session_actor(uid);
            }
            _ => {
                return Err(json_err(StatusCode::UNAUTHORIZED, "unauthorized"));
            }
        }
    }
    Err(json_err(StatusCode::UNAUTHORIZED, "unauthorized"))
}

async fn swarm_admin_only_middleware(
    State(st): State<WebAppState>,
    req: Request,
    next: Next,
) -> Response {
    let eff_cfg = req
        .extensions()
        .get::<EffectiveWebConfig>()
        .map(|c| c.0.as_ref())
        .unwrap_or(&st.cfg);
    let principal = req
        .extensions()
        .get::<Option<AuthPrincipal>>()
        .and_then(|p| p.as_ref());
    if let Err(resp) = resolve_swarm_admin_actor(&st, eff_cfg, req.headers(), principal).await {
        return resp;
    }
    if let Err(e) = st.control.require_module_enabled(ModuleId::Swarm).await {
        return swarm_err_response(&e);
    }
    next.run(req).await
}

async fn handle_read(
    st: WebAppState,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    principal_ext: Option<Extension<Option<AuthPrincipal>>>,
    headers: HeaderMap,
    action: &'static str,
) -> Response {
    let eff_cfg = eff_cfg_ext
        .as_ref()
        .map(|Extension(c)| c.0.as_ref())
        .unwrap_or(&st.cfg);
    let principal = principal_ext.as_ref().and_then(|Extension(p)| p.as_ref());
    let actor = match resolve_swarm_admin_actor(&st, eff_cfg, &headers, principal).await {
        Ok(a) => a,
        Err(resp) => return resp,
    };
    if let Err(e) = st.control.require_module_enabled(ModuleId::Swarm).await {
        return swarm_err_response(&e);
    }
    match st.control.swarm_dispatch(action, json!({}), &actor).await {
        Ok(mut v) => {
            redact_swarm_tokens_in_value(&mut v);
            Json(v).into_response()
        }
        Err(e) => swarm_err_response(&e),
    }
}

async fn handle_two_phase_write(
    st: WebAppState,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    principal_ext: Option<Extension<Option<AuthPrincipal>>>,
    headers: HeaderMap,
    action: &'static str,
    body: Value,
) -> Response {
    let eff_cfg = eff_cfg_ext
        .as_ref()
        .map(|Extension(c)| c.0.as_ref())
        .unwrap_or(&st.cfg);
    let principal = principal_ext.as_ref().and_then(|Extension(p)| p.as_ref());
    let actor = match resolve_swarm_admin_actor(&st, eff_cfg, &headers, principal).await {
        Ok(a) => a,
        Err(resp) => return resp,
    };
    if let Err(e) = st.control.require_module_enabled(ModuleId::Swarm).await {
        return swarm_err_response(&e);
    }
    if !body.is_object() {
        return json_err(StatusCode::BAD_REQUEST, "expected JSON object body");
    }

    let dry_run = match body.get("dry_run") {
        None => true,
        Some(Value::Bool(b)) => *b,
        Some(_) => return json_err(StatusCode::BAD_REQUEST, "dry_run must be a boolean"),
    };
    let command = match SwarmMutation::prepare(st.control.as_ref(), action, &actor).await {
        Ok(command) => command,
        Err(e) => return swarm_err_response(&e),
    };
    let digest = command.bind(payload_digest_hex(&body));

    if dry_run {
        let mut preview_req = body.clone();
        if let Value::Object(ref mut obj) = preview_req {
            obj.insert("dry_run".into(), json!(true));
            obj.remove("confirm_token");
        }
        let preview = match command.dispatch(preview_req).await {
            Ok(mut v) => {
                redact_swarm_tokens_in_value(&mut v);
                v
            }
            Err(e) => return swarm_err_response(&e),
        };
        let exp = chrono::Utc::now().timestamp() + CONFIRM_TTL_SECS;
        // Bind consent to the exact server-side library snapshot or job to stop.
        let digest = if action == "ingest_backfill" {
            let mut scoped = body.clone();
            scoped["plan_id"] = preview["plan_id"].clone();
            payload_digest_hex(&scoped)
        } else {
            digest
        };
        let confirm_token = sign_confirm_token(action, &actor, &digest, exp);
        return Json(json!({
            "dry_run": true,
            "action": action,
            "confirm_token": confirm_token,
            "expires_in_secs": CONFIRM_TTL_SECS,
            "preview": preview,
        }))
        .into_response();
    }

    let Some(token) = body
        .get("confirm_token")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    else {
        return json_err(
            StatusCode::CONFLICT,
            "confirm_token required when dry_run=false; run dry_run preview first",
        );
    };
    if let Err(msg) = verify_and_consume_confirm_token(action, &actor, &digest, token) {
        return json_err(StatusCode::CONFLICT, msg);
    }
    match command.dispatch(body).await {
        Ok(mut v) => {
            redact_swarm_tokens_in_value(&mut v);
            Json(v).into_response()
        }
        Err(e) => swarm_err_response(&e),
    }
}

macro_rules! swarm_get_handler {
    ($fn_name:ident, $action:literal) => {
        async fn $fn_name(
            State(st): State<WebAppState>,
            eff_cfg: Option<Extension<EffectiveWebConfig>>,
            principal: Option<Extension<Option<AuthPrincipal>>>,
            headers: HeaderMap,
        ) -> Response {
            handle_read(st, eff_cfg, principal, headers, $action).await
        }
    };
}

macro_rules! swarm_post_handler {
    ($fn_name:ident, $action:literal) => {
        async fn $fn_name(
            State(st): State<WebAppState>,
            eff_cfg: Option<Extension<EffectiveWebConfig>>,
            principal: Option<Extension<Option<AuthPrincipal>>>,
            headers: HeaderMap,
            body: Option<Json<Value>>,
        ) -> Response {
            let val = body.map(|Json(v)| v).unwrap_or_else(|| json!({}));
            handle_two_phase_write(st, eff_cfg, principal, headers, $action, val).await
        }
    };
}

swarm_get_handler!(get_status, "status");
swarm_get_handler!(get_file_repairs, "file_repairs");
swarm_post_handler!(post_rebuild_files, "rebuild_files");
swarm_get_handler!(get_standing, "standing");
swarm_get_handler!(get_tree, "tree");
swarm_get_handler!(get_requests, "requests");
swarm_get_handler!(get_bounties, "bounties");
swarm_get_handler!(get_flags, "flags");
swarm_get_handler!(get_ingest_policy, "ingest_policy");
swarm_get_handler!(get_diagnostics, "diagnostics");
swarm_get_handler!(get_ignition, "ignition");

swarm_post_handler!(post_invites, "invites");
swarm_post_handler!(post_adopt, "adopt");
swarm_post_handler!(post_subtree_freeze, "subtree_freeze");
swarm_post_handler!(post_cryo_freeze, "cryo_freeze");
swarm_post_handler!(post_requests, "request_create");
swarm_post_handler!(post_bounties_fill, "bounty_fill");
swarm_post_handler!(post_flags, "flag_submit");
swarm_post_handler!(post_retract, "retract");
swarm_post_handler!(post_ingest_policy, "ingest_policy_set");
swarm_post_handler!(post_ingest_backfill, "ingest_backfill");
swarm_post_handler!(post_ingest_preview, "ingest_preview");
swarm_post_handler!(post_vouchers_redeem, "voucher_redeem");
swarm_post_handler!(post_vouchers_reconcile, "voucher_reconcile");
swarm_post_handler!(post_billing_activate_seat, "billing_activate_seat");
swarm_post_handler!(
    post_billing_confirm_activation,
    "billing_confirm_activation"
);
swarm_post_handler!(post_capmail_sync, "capmail_sync");
swarm_post_handler!(post_capmail_ping, "capmail_ping");
swarm_post_handler!(post_capmail_announce, "capmail_announce");
swarm_post_handler!(post_epoch_install, "epoch_install");

pub(crate) fn router(state: WebAppState) -> Router<WebAppState> {
    Router::new()
        .route("/api/v1/swarm/status", get(get_status))
        .route(
            "/api/v1/swarm/file-repairs",
            get(get_file_repairs).post(post_rebuild_files),
        )
        .route("/api/v1/swarm/standing", get(get_standing))
        .route("/api/v1/swarm/tree", get(get_tree))
        .route(
            "/api/v1/swarm/requests",
            get(get_requests).post(post_requests),
        )
        .route("/api/v1/swarm/bounties", get(get_bounties))
        .route("/api/v1/swarm/bounties/fill", post(post_bounties_fill))
        .route("/api/v1/swarm/flags", get(get_flags).post(post_flags))
        .route(
            "/api/v1/swarm/ingest/policy",
            get(get_ingest_policy).post(post_ingest_policy),
        )
        .route("/api/v1/swarm/ingest/backfill", post(post_ingest_backfill))
        .route("/api/v1/swarm/ingest/preview", post(post_ingest_preview))
        .route("/api/v1/swarm/diagnostics", get(get_diagnostics))
        .route("/api/v1/swarm/ignition", get(get_ignition))
        .route("/api/v1/swarm/invites", post(post_invites))
        .route("/api/v1/swarm/adopt", post(post_adopt))
        .route("/api/v1/swarm/subtree-freeze", post(post_subtree_freeze))
        .route("/api/v1/swarm/cryo-freeze", post(post_cryo_freeze))
        .route("/api/v1/swarm/retract", post(post_retract))
        .route("/api/v1/swarm/vouchers/redeem", post(post_vouchers_redeem))
        .route(
            "/api/v1/swarm/vouchers/reconcile",
            post(post_vouchers_reconcile),
        )
        .route(
            "/api/v1/swarm/billing/activate-seat",
            post(post_billing_activate_seat),
        )
        .route(
            "/api/v1/swarm/billing/confirm-activation",
            post(post_billing_confirm_activation),
        )
        .route("/api/v1/swarm/capmail/sync", post(post_capmail_sync))
        .route("/api/v1/swarm/capmail/ping", post(post_capmail_ping))
        .route(
            "/api/v1/swarm/capmail/announce",
            post(post_capmail_announce),
        )
        .route("/api/v1/swarm/epoch/install", post(post_epoch_install))
        .route_layer(middleware::from_fn_with_state(
            state,
            swarm_admin_only_middleware,
        ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use axum::body::Body;
    use axum::http::Request as HttpRequest;
    use monarr_core::{ModuleDescriptor, ModuleState, Result as MResult};
    use monarr_kernel::ControlPlane;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tower::ServiceExt;

    struct MockSwarmControl {
        enabled: bool,
        non_admin_session: bool,
        policy_version: AtomicUsize,
    }

    #[async_trait]
    impl ControlPlane for MockSwarmControl {
        async fn status_json(&self) -> MResult<Value> {
            Ok(json!({ "ok": true }))
        }
        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            vec![ModuleDescriptor {
                id: ModuleId::Swarm,
                display_name: "Monarr Mycelium".into(),
                description: "test".into(),
                compiled: true,
                enabled: self.enabled,
                state: if self.enabled {
                    ModuleState::Running
                } else {
                    ModuleState::Disabled
                },
                last_error: None,
            }]
        }
        async fn toggle_module(&self, id: ModuleId, enabled: bool) -> MResult<ModuleDescriptor> {
            Ok(ModuleDescriptor {
                id,
                display_name: "Monarr Mycelium".into(),
                description: "test".into(),
                compiled: true,
                enabled,
                state: ModuleState::Running,
                last_error: None,
            })
        }
        async fn require_module_enabled(&self, id: ModuleId) -> MResult<()> {
            if id == ModuleId::Swarm && !self.enabled {
                return Err(MonarrError::ModuleDisabled(ModuleId::Swarm));
            }
            Ok(())
        }
        async fn get_redacted_config(&self) -> MResult<Value> {
            Ok(json!({}))
        }
        async fn patch_config(&self, _patch: Value) -> MResult<Value> {
            Ok(json!({}))
        }
        async fn seerr_validate_session(&self, token: &str) -> MResult<Value> {
            if token == "req-sess" && self.non_admin_session {
                return Ok(json!({
                    "valid": true,
                    "user": { "id": "u-req", "role": "requester", "username": "guest" }
                }));
            }
            if token == "adm-sess" {
                return Ok(json!({
                    "valid": true,
                    "user": { "id": "u-adm", "role": "admin", "username": "admin" }
                }));
            }
            Ok(json!({ "valid": false }))
        }
        async fn mycelium_web_read(
            &self,
            user_id: &str,
            request: monarr_kernel::control::MyceliumWebRead,
        ) -> Result<Value, monarr_kernel::control::MyceliumWebError> {
            use monarr_kernel::control::{MyceliumWebError as Error, MyceliumWebRead as Read};
            if user_id != "u-adm" {
                return Err(Error::Denied);
            }
            match request {
                Read::Pairing {} => Ok(json!({"client":"web"})),
                Read::GetReadiness {} => Ok(json!({"ready":true})),
                Read::ListReleases { after: Some(_), .. } => Err(Error::StaleCursor),
                Read::ListReleases { .. } => Ok(json!({"count":3})),
            }
        }
        async fn swarm_policy_revision(&self) -> MResult<String> {
            Ok(self.policy_version.load(Ordering::Relaxed).to_string())
        }
        async fn swarm_set_policy(&self, payload: Value, _: &str, base: &str) -> MResult<Value> {
            assert_eq!(self.swarm_policy_revision().await?, base);
            let apply = payload["dry_run"] == false;
            if apply {
                self.policy_version.fetch_add(1, Ordering::Relaxed);
            }
            Ok(json!({"applied":apply}))
        }
        async fn swarm_dispatch(
            &self,
            action: &str,
            payload: Value,
            actor: &str,
        ) -> MResult<Value> {
            if !self.enabled {
                return Err(MonarrError::ModuleDisabled(ModuleId::Swarm));
            }
            Ok(json!({
                "action": action,
                "actor": actor,
                "dry_run": payload.get("dry_run").and_then(Value::as_bool).unwrap_or(false),
                "urgent_count": 0,
                "standing_state": 0,
                "lease_ttl_secs": 3600,
                "psk_ttl_secs": 1800,
                "catalog_sync_age_secs": 5,
                "pos_wake_margin_ms": 250,
                "ignition_bucket": "cohort_normal",
                "private_swarm_peers": 3,
                "auto_ingest_paused_reason": Value::Null,
                "cryo_active": false,
                "echo_token": "cap1.should_be_redacted",
            }))
        }
    }

    fn make_state(enabled: bool) -> WebAppState {
        WebAppState {
            cfg: crate::WebConfig {
                auth_token: Some(SecretString::new("admin-tok")),
                auth_bypass_local_lan: false,
                ..Default::default()
            },
            control: Arc::new(MockSwarmControl {
                enabled,
                non_admin_session: true,
                policy_version: AtomicUsize::new(0),
            }),
            mcp: None,
            events: monarr_core::EventBus::default(),
        }
    }

    #[tokio::test]
    async fn standalone_reader_requires_a_direct_admin_session_through_delivery() {
        use axum::extract::ConnectInfo;
        use std::net::SocketAddr;
        let state = make_state(false);
        let mut principal = AuthPrincipal::admin_token();
        principal.kind = "session".into();
        principal.user_id = Some("u-adm".into());
        let request = |body: Value| {
            let mut req = HttpRequest::post("/api/v1/ecosystem/mycelium/read")
                .header("host", "127.0.0.1:8787")
                .header("origin", "http://127.0.0.1:8787")
                .header("content-type", "application/json")
                .header("cookie", "monarr_session=adm-sess")
                .body(Body::from(body.to_string()))
                .unwrap();
            req.extensions_mut().insert(ConnectInfo(
                "127.0.0.1:51230".parse::<SocketAddr>().unwrap(),
            ));
            req.extensions_mut().insert(Some(principal.clone()));
            req
        };
        let call = |req| crate::mycelium_reader::read(State(state.clone()), req);
        for method in ["pairing", "get_readiness", "list_releases"] {
            let result = call(request(json!({"method":method}))).await;
            assert_eq!(result.status(), StatusCode::OK);
            assert_eq!(result.headers()["cache-control"], "private, no-store");
        }
        let base = || request(json!({"method":"get_readiness"}));
        for (name, value) in [
            ("origin", "https://elsewhere.invalid"),
            ("sec-fetch-site", "same-site"),
            ("x-forwarded-for", "127.0.0.1"),
            ("authorization", "Bearer admin-tok"),
            ("x-api-key", "admin-tok"),
            // Simulate logout and loss of role after initial authentication.
            ("cookie", "monarr_session=expired"),
            ("cookie", "monarr_session=req-sess"),
        ] {
            let mut req = base();
            req.headers_mut().insert(name, value.parse().unwrap());
            assert_eq!(call(req).await.status(), StatusCode::FORBIDDEN, "{name}");
        }
        let mut requester = principal.clone();
        requester.is_admin = false;
        let mut other = principal.clone();
        other.user_id = Some("other".into());
        for actor in [
            AuthPrincipal::lan_bypass(),
            AuthPrincipal::admin_token(),
            requester,
            other,
        ] {
            let mut req = base();
            req.extensions_mut().insert(Some(actor));
            req.headers_mut()
                .insert("x-actor", "u-adm".parse().unwrap());
            assert_eq!(call(req).await.status(), StatusCode::FORBIDDEN);
        }
        let mut remote = base();
        remote.extensions_mut().insert(ConnectInfo(
            "192.0.2.1:51230".parse::<SocketAddr>().unwrap(),
        ));
        assert_eq!(call(remote).await.status(), StatusCode::FORBIDDEN);
        let mut missing = base();
        missing.headers_mut().remove("origin");
        assert_eq!(call(missing).await.status(), StatusCode::FORBIDDEN);
        for bad in [
            json!({"method":"list_releases","user_id":"u-adm"}),
            json!({"method":"get_readiness","socket":"other"}),
            json!({"method":"commit_action"}),
            json!({"method":"list_releases","query":"x".repeat(8192)}),
        ] {
            assert_eq!(call(request(bad)).await.status(), StatusCode::BAD_REQUEST);
        }
        assert_eq!(
            call(request(json!({"method":"list_releases","after":"old"})))
                .await
                .status(),
            StatusCode::CONFLICT
        );
    }

    #[tokio::test]
    async fn unconfigured_auth_and_lan_bypass_cannot_grant_swarm_admin() {
        let mut state = make_state(true);
        state.cfg.auth_token = None;
        let headers = HeaderMap::new();
        for (principal, expected) in [
            (None, StatusCode::UNAUTHORIZED),
            (Some(AuthPrincipal::admin_token()), StatusCode::UNAUTHORIZED),
            (Some(AuthPrincipal::lan_bypass()), StatusCode::FORBIDDEN),
        ] {
            let error = resolve_swarm_admin_actor(&state, &state.cfg, &headers, principal.as_ref())
                .await
                .unwrap_err();
            assert_eq!(error.status(), expected);
        }
    }

    #[tokio::test]
    async fn consent_uses_identified_sessions_and_the_current_admin_credential() {
        let mut state = make_state(true);
        let shared = AuthPrincipal::admin_token();
        let mut user = shared.clone();
        user.kind = "session".into();
        let mut headers = HeaderMap::new();
        for missing in [None, Some(" "), Some("bad\nid")] {
            user.user_id = missing.map(str::to_owned);
            let err = resolve_swarm_admin_actor(&state, &state.cfg, &headers, Some(&user))
                .await
                .unwrap_err();
            assert_eq!(err.status(), StatusCode::FORBIDDEN);
        }
        assert!(
            resolve_swarm_admin_actor(&state, &state.cfg, &headers, Some(&shared))
                .await
                .is_err()
        );
        user.user_id = Some("u-adm".into());
        let first = resolve_swarm_admin_actor(&state, &state.cfg, &headers, Some(&user))
            .await
            .unwrap();
        headers.insert("authorization", "Bearer adm-sess".parse().unwrap());
        assert_eq!(
            resolve_swarm_admin_actor(&state, &state.cfg, &headers, None)
                .await
                .unwrap(),
            first
        );

        // The same display name and a caller-supplied identity have no authority.
        headers.insert("x-actor", first.parse().unwrap());
        user.user_id = Some("u-second".into());
        let other = resolve_swarm_admin_actor(&state, &state.cfg, &headers, Some(&user))
            .await
            .unwrap();
        headers.insert("authorization", "Bearer admin-tok".parse().unwrap());
        let token = resolve_swarm_admin_actor(&state, &state.cfg, &headers, Some(&shared))
            .await
            .unwrap();
        assert_eq!(
            resolve_swarm_admin_actor(&state, &state.cfg, &headers, None)
                .await
                .unwrap(),
            token
        );
        assert!(!token.contains("admin-tok"));
        state.cfg.auth_token = Some(SecretString::new("rotated"));
        assert!(
            resolve_swarm_admin_actor(&state, &state.cfg, &headers, Some(&shared))
                .await
                .is_err()
        );
        headers.insert("authorization", "Bearer rotated".parse().unwrap());
        let rotated = resolve_swarm_admin_actor(&state, &state.cfg, &headers, Some(&shared))
            .await
            .unwrap();

        for (actor, wrong) in [(&first, &other), (&first, &token), (&token, &rotated)] {
            let digest = Uuid::new_v4().to_string();
            let proof = sign_confirm_token(
                "ingest_backfill",
                actor,
                &digest,
                chrono::Utc::now().timestamp() + CONFIRM_TTL_SECS,
            );
            assert!(
                verify_and_consume_confirm_token("ingest_backfill", wrong, &digest, &proof)
                    .is_err()
            );
            verify_and_consume_confirm_token("ingest_backfill", actor, &digest, &proof).unwrap();
        }
    }

    fn make_app(enabled: bool) -> Router {
        let state = make_state(enabled);
        router(state.clone()).with_state(state)
    }

    #[tokio::test]
    async fn sharing_policy_confirmation_requires_the_reviewed_revision() {
        let app = make_app(true);
        let send = |body: Value| {
            app.clone().oneshot(
                HttpRequest::post("/api/v1/swarm/ingest/policy")
                    .header("authorization", "Bearer admin-tok")
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
        };
        let preview = |body| {
            let call = send(body);
            async move {
                let response = call.await.unwrap();
                assert_eq!(response.status(), StatusCode::OK);
                let bytes = axum::body::to_bytes(response.into_body(), 4096)
                    .await
                    .unwrap();
                let reply: Value = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(reply["preview"]["applied"], false);
                reply["confirm_token"].as_str().unwrap().to_owned()
            }
        };
        let schedule = json!({"auto_backfill_enabled":true, "policy_revision":"forged"});
        let mut limit = json!({"max_auto_publishes_per_hour":1});
        let old = preview(schedule.clone()).await;
        limit["confirm_token"] = json!(preview(limit.clone()).await);
        limit["dry_run"] = json!(false);
        assert_eq!(send(limit).await.unwrap().status(), StatusCode::OK);
        let mut apply = schedule.clone();
        apply["dry_run"] = json!(false);
        apply["confirm_token"] = json!(old);
        assert_eq!(
            send(apply.clone()).await.unwrap().status(),
            StatusCode::CONFLICT
        );
        apply["confirm_token"] = json!(preview(schedule).await);
        assert_eq!(send(apply.clone()).await.unwrap().status(), StatusCode::OK);
        assert_eq!(send(apply).await.unwrap().status(), StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn swarm_routes_enforce_admin_only_503_when_disabled_and_two_phase_confirm() {
        // 1. Disabled module -> 503 Service Unavailable for admin.
        let disabled = make_app(false);
        let r503 = disabled
            .oneshot(
                HttpRequest::builder()
                    .uri("/api/v1/swarm/status")
                    .header("Authorization", "Bearer admin-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r503.status(), StatusCode::SERVICE_UNAVAILABLE);

        // 2. Enabled: unauth -> 401; non-admin /requests session -> 403; admin -> 200.
        let app = make_app(true);
        let r401 = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .uri("/api/v1/swarm/status")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r401.status(), StatusCode::UNAUTHORIZED);

        let r403 = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .uri("/api/v1/swarm/status")
                    .header("Cookie", "monarr_session=req-sess")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r403.status(), StatusCode::FORBIDDEN);

        let r200 = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .uri("/api/v1/swarm/status")
                    .header("Authorization", "Bearer admin-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r200.status(), StatusCode::OK);
        let raw = axum::body::to_bytes(r200.into_body(), 64 * 1024)
            .await
            .unwrap();
        let txt = String::from_utf8(raw.to_vec()).unwrap();
        assert!(!txt.contains("Swarm_Root_SK"));
        assert!(!txt.contains("is_founder"));

        // 3. 2-phase write: missing token -> 409; dry_run preview issues token -> bound execute -> 200; replay -> 409.
        let no_tok = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/api/v1/swarm/invites")
                    .header("Authorization", "Bearer admin-tok")
                    .header("Content-Type", "application/json")
                    .body(Body::from(r#"{"dry_run":false,"note":"x"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(no_tok.status(), StatusCode::CONFLICT);

        let preview = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/api/v1/swarm/invites")
                    .header("Authorization", "Bearer admin-tok")
                    .header("Content-Type", "application/json")
                    .body(Body::from(r#"{"dry_run":true,"note":"friend"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(preview.status(), StatusCode::OK);
        let p_bytes = axum::body::to_bytes(preview.into_body(), 64 * 1024)
            .await
            .unwrap();
        let p_json: Value = serde_json::from_slice(&p_bytes).unwrap();
        assert!(!p_json.to_string().contains("cap1."));
        let tok = p_json["confirm_token"].as_str().unwrap().to_string();

        // Tampered payload rejected with 409.
        let tampered = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/api/v1/swarm/invites")
                    .header("Authorization", "Bearer admin-tok")
                    .header("Content-Type", "application/json")
                    .body(Body::from(
                        json!({"dry_run":false,"note":"other","confirm_token":tok}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(tampered.status(), StatusCode::CONFLICT);

        // Bound execution succeeds once, then replay is rejected.
        let ok_exec = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/api/v1/swarm/invites")
                    .header("Authorization", "Bearer admin-tok")
                    .header("Content-Type", "application/json")
                    .body(Body::from(
                        json!({"dry_run":false,"note":"friend","confirm_token":tok}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok_exec.status(), StatusCode::OK);
        let exec_bytes = axum::body::to_bytes(ok_exec.into_body(), 64 * 1024)
            .await
            .unwrap();
        assert!(!String::from_utf8_lossy(&exec_bytes).contains("cap1."));

        let replay = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/api/v1/swarm/invites")
                    .header("Authorization", "Bearer admin-tok")
                    .header("Content-Type", "application/json")
                    .body(Body::from(
                        json!({"dry_run":false,"note":"friend","confirm_token":format!(" 0{tok} ")}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(replay.status(), StatusCode::CONFLICT);

        // 4. New voucher reconcile + hosted billing activation routes enforce auth and 2-phase confirm.
        for (uri, payload) in [
            ("/api/v1/swarm/vouchers/reconcile", json!({"dry_run":true})),
            (
                "/api/v1/swarm/billing/activate-seat",
                json!({"dry_run":true,"ticket":"svch1.secret"}),
            ),
            (
                "/api/v1/swarm/billing/confirm-activation",
                json!({"dry_run":true,"proof":"svch1.proof"}),
            ),
        ] {
            let unauth = app
                .clone()
                .oneshot(
                    HttpRequest::builder()
                        .method("POST")
                        .uri(uri)
                        .header("Content-Type", "application/json")
                        .body(Body::from(payload.to_string()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED, "{uri}");

            let forbidden = app
                .clone()
                .oneshot(
                    HttpRequest::builder()
                        .method("POST")
                        .uri(uri)
                        .header("Cookie", "monarr_session=req-sess")
                        .header("Content-Type", "application/json")
                        .body(Body::from(payload.to_string()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(forbidden.status(), StatusCode::FORBIDDEN, "{uri}");

            let prev = app
                .clone()
                .oneshot(
                    HttpRequest::builder()
                        .method("POST")
                        .uri(uri)
                        .header("Authorization", "Bearer admin-tok")
                        .header("Content-Type", "application/json")
                        .body(Body::from(payload.to_string()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(prev.status(), StatusCode::OK, "{uri}");
            let bytes = axum::body::to_bytes(prev.into_body(), 64 * 1024)
                .await
                .unwrap();
            let text = String::from_utf8_lossy(&bytes);
            assert!(!text.contains("svch1."), "{uri}");
            assert!(!text.contains("cap1."), "{uri}");
        }
    }
}
