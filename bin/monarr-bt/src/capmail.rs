use crate::config::CapMailConfig;
use async_trait::async_trait;
use axum::http::StatusCode;
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use monarr_capmail::{
    canonical_args_sha256, decode_and_verify_cap_token, decode_ed25519_pubkey_b64,
    load_or_create_key_0600, verify_approval_decision, CapMailBridgeClient, CapMailBridgeConfig,
    CapabilityError, CapabilityPreset, ControlCapabilityClaims, DaemonEd25519Key,
    DiscoveredCapMailPeer, InMemoryRevocationChecker, PinnedCapMailPeer, SemanticCard,
    SignedCapabilityToken, MAX_OUTBOUND_POW_BITS,
};
use monarr_core::secret::{redact_audit_detail, strip_dangerous_invisible_and_control};

fn redact_capmail_detail(raw: &str) -> String {
    strip_dangerous_invisible_and_control(&redact_audit_detail(raw))
}
use monarr_core::{ModuleState, MonarrError, MonarrEvent, Result};
use monarr_db::Database;
use monarr_mcp::{McpCallerPolicy, RemoteApprovalCheck, RemoteApprovalGate, RemoteApprovalVerdict};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock as StdRwLock};
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, Mutex};
use tokio_util::sync::CancellationToken;
use tracing::warn;
use zeroize::Zeroizing;

const KV_REVOKED_INDEX: &str = "capmail:revoked_index";
const KV_REVOKED_PREFIX: &str = "capmail:revoked:";
const KV_APPROVAL_PREFIX: &str = "capmail:approval:";
const KV_APPROVAL_BY_DIGEST_PREFIX: &str = "capmail:approval_by_digest:";
const MAX_COOLDOWN_ENTRIES: usize = 1024;
const MAX_TOKEN_ID_LEN: usize = 256;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RevocationRecord {
    pub token_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub revoked_at: DateTime<Utc>,
    pub revoked_by: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingApprovalRecord {
    pub approval_id: String,
    pub token_id: String,
    pub actor_id: String,
    pub tool: String,
    pub action_desc: String,
    pub args_sha256: String,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    pub status: String,
    pub consumed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approver_email: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub webauthn_verified: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision_note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision_expires_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decided_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub consumed_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone)]
pub struct ApprovalDecisionError {
    pub status: StatusCode,
    pub code: &'static str,
    pub message: String,
}

impl ApprovalDecisionError {
    fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CapMailStatusCounters {
    pub auth_successes: u64,
    pub auth_denials: u64,
    pub tokens_revoked: u64,
    pub approvals_requested: u64,
    pub approvals_granted: u64,
    pub approvals_denied: u64,
    pub alerts_sent: u64,
    pub alerts_failed: u64,
    pub alerts_suppressed_cooldown: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CapMailStatusSnapshot {
    pub enabled: bool,
    pub node_domain: String,
    pub identity_public_key_b64: String,
    pub key_path: String,
    pub key_permissions_ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key_mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub muddle_base_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub muddle_server_pubkey_b64: Option<String>,
    pub muddle_capability_configured: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alert_recipient: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approval_recipient: Option<String>,
    pub trusted_approvers_count: usize,
    pub trusted_approver_emails: Vec<String>,
    pub require_remote_approval_for_destructive: bool,
    pub require_webauthn_for_approval: bool,
    pub alert_cooldown_secs: u64,
    pub approval_ttl_secs: u64,
    pub max_outbound_pow_bits: u32,
    pub allow_private_endpoints: bool,
    pub revoked_tokens_count: usize,
    pub counters: CapMailStatusCounters,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_alert_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_alert_ok: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_alert_error: Option<String>,
}

#[derive(Debug, Clone, Default)]
struct AlertDeliveryState {
    last_alert_at: Option<DateTime<Utc>>,
    last_alert_ok: Option<bool>,
    last_alert_error: Option<String>,
}

pub struct CapMailRuntime {
    active: bool,
    cfg: Arc<StdRwLock<CapMailConfig>>,
    key: Option<DaemonEd25519Key>,
    key_path: PathBuf,
    db: Database,
    revocations: InMemoryRevocationChecker,
    revocation_lock: Mutex<()>,
    approval_lock: Mutex<()>,
    cached_peer: Mutex<Option<(String, String, PinnedCapMailPeer)>>,
    alert_cooldowns: Mutex<HashMap<(String, String), Instant>>,
    alert_state: StdRwLock<AlertDeliveryState>,
    auth_successes: AtomicU64,
    auth_denials: AtomicU64,
    tokens_revoked: AtomicU64,
    approvals_requested: AtomicU64,
    approvals_granted: AtomicU64,
    approvals_denied: AtomicU64,
    alerts_sent: AtomicU64,
    alerts_failed: AtomicU64,
    alerts_suppressed_cooldown: AtomicU64,
}

impl CapMailRuntime {
    pub async fn new(
        cfg: Arc<StdRwLock<CapMailConfig>>,
        key_path: PathBuf,
        db: Database,
        active: bool,
    ) -> Result<Arc<Self>> {
        let revocations = InMemoryRevocationChecker::new();
        let key = if active {
            let loaded = load_or_create_key_0600(&key_path).map_err(|e| {
                MonarrError::Config(format!(
                    "failed to load or create CAPMail Ed25519 key '{}': {e}",
                    key_path.display()
                ))
            })?;
            let indexed = load_revoked_index(&db).await?;
            for tid in indexed {
                revocations.revoke(tid);
            }
            Some(loaded)
        } else {
            None
        };

        Ok(Arc::new(Self {
            active,
            cfg,
            key,
            key_path,
            db,
            revocations,
            revocation_lock: Mutex::new(()),
            approval_lock: Mutex::new(()),
            cached_peer: Mutex::new(None),
            alert_cooldowns: Mutex::new(HashMap::new()),
            alert_state: StdRwLock::new(AlertDeliveryState::default()),
            auth_successes: AtomicU64::new(0),
            auth_denials: AtomicU64::new(0),
            tokens_revoked: AtomicU64::new(0),
            approvals_requested: AtomicU64::new(0),
            approvals_granted: AtomicU64::new(0),
            approvals_denied: AtomicU64::new(0),
            alerts_sent: AtomicU64::new(0),
            alerts_failed: AtomicU64::new(0),
            alerts_suppressed_cooldown: AtomicU64::new(0),
        }))
    }

    pub fn is_active(&self) -> bool {
        self.active && self.key.is_some() && self.config_snapshot().enabled
    }

    pub fn key_path(&self) -> &Path {
        &self.key_path
    }

    pub fn public_key_b64(&self) -> String {
        self.key
            .as_ref()
            .map(DaemonEd25519Key::public_key_b64)
            .unwrap_or_default()
    }

    pub fn config_snapshot(&self) -> CapMailConfig {
        self.cfg.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn counters_snapshot(&self) -> CapMailStatusCounters {
        CapMailStatusCounters {
            auth_successes: self.auth_successes.load(Ordering::Relaxed),
            auth_denials: self.auth_denials.load(Ordering::Relaxed),
            tokens_revoked: self.tokens_revoked.load(Ordering::Relaxed),
            approvals_requested: self.approvals_requested.load(Ordering::Relaxed),
            approvals_granted: self.approvals_granted.load(Ordering::Relaxed),
            approvals_denied: self.approvals_denied.load(Ordering::Relaxed),
            alerts_sent: self.alerts_sent.load(Ordering::Relaxed),
            alerts_failed: self.alerts_failed.load(Ordering::Relaxed),
            alerts_suppressed_cooldown: self.alerts_suppressed_cooldown.load(Ordering::Relaxed),
        }
    }

    /// Verify a `cap1.<b64url>` bearer capability token, checking cryptographic signature,
    /// expiry, in-memory and dynamic SQLite KV revocation (for both `token_id` and
    /// `parent_token_id`), and optional HTTP scope, converting it into `McpCallerPolicy`.
    pub async fn verify_bearer_capability(
        &self,
        raw_token: &str,
        required_http_scope: Option<&str>,
    ) -> std::result::Result<McpCallerPolicy, CapabilityError> {
        let cfg = self.config_snapshot();
        if !self.active || !cfg.enabled {
            self.auth_denials.fetch_add(1, Ordering::Relaxed);
            return Err(CapabilityError::ScopeDenied(
                "CAPMail capability auth is inactive (restricted to remote installs with [daemon].deployment_mode = \"remote\" and [capmail].enabled = true)".into(),
            ));
        }
        let Some(ref key) = self.key else {
            self.auth_denials.fetch_add(1, Ordering::Relaxed);
            return Err(CapabilityError::ScopeDenied(
                "CAPMail identity key is not loaded".into(),
            ));
        };

        let (token, scope) = match decode_and_verify_cap_token(
            &key.public_key_bytes(),
            raw_token,
            &self.revocations,
        ) {
            Ok(v) => v,
            Err(err) => {
                self.auth_denials.fetch_add(1, Ordering::Relaxed);
                return Err(err);
            }
        };

        // Dynamically consult SQLite KV so external/offline revocations take effect immediately.
        match self.is_token_revoked_in_db(&token.claims.token_id).await {
            Ok(true) => {
                self.revocations.revoke(token.claims.token_id.clone());
                self.auth_denials.fetch_add(1, Ordering::Relaxed);
                return Err(CapabilityError::Revoked(format!(
                    "capability '{}' has been revoked",
                    token.claims.token_id
                )));
            }
            Ok(false) => {}
            Err(err) => {
                self.auth_denials.fetch_add(1, Ordering::Relaxed);
                return Err(CapabilityError::Revoked(format!(
                    "capability revocation lookup failed: {err}"
                )));
            }
        }

        if let Some(ref parent_id) = token.claims.parent_token_id {
            match self.is_token_revoked_in_db(parent_id).await {
                Ok(true) => {
                    self.revocations.revoke(parent_id.clone());
                    self.auth_denials.fetch_add(1, Ordering::Relaxed);
                    return Err(CapabilityError::ParentRevoked(format!(
                        "parent capability '{parent_id}' has been revoked"
                    )));
                }
                Ok(false) => {}
                Err(err) => {
                    self.auth_denials.fetch_add(1, Ordering::Relaxed);
                    return Err(CapabilityError::ParentRevoked(format!(
                        "parent capability revocation lookup failed: {err}"
                    )));
                }
            }
        }

        if let Some(req_scope) = required_http_scope {
            if !scope.permits_http_scope(req_scope) {
                self.auth_denials.fetch_add(1, Ordering::Relaxed);
                return Err(CapabilityError::ScopeDenied(format!(
                    "capability lacks required HTTP scope '{req_scope}'"
                )));
            }
        }

        self.auth_successes.fetch_add(1, Ordering::Relaxed);
        Ok(McpCallerPolicy {
            actor_id: format!("cap:{}:{}", token.claims.token_id, token.claims.subject),
            token_id: token.claims.token_id,
            allowed_tools: scope.allowed_tools,
            allow_destructive: scope.allow_destructive,
            require_remote_hitl: scope.require_remote_hitl,
            allowed_download_roots: scope.allowed_download_roots,
            approved_args_fingerprints: HashSet::new(),
        })
    }

    async fn is_token_revoked_in_db(&self, token_id: &str) -> std::result::Result<bool, String> {
        let key = format!("{KV_REVOKED_PREFIX}{token_id}");
        self.db
            .get_kv(&key)
            .await
            .map(|opt| opt.is_some())
            .map_err(|e| e.to_string())
    }

    /// Persist a capability revocation in SQLite KV and sync into the in-memory checker.
    pub async fn revoke_token(
        &self,
        token_id: &str,
        reason: Option<&str>,
        revoked_by: &str,
    ) -> Result<RevocationRecord> {
        let _guard = self.revocation_lock.lock().await;
        let rec = persist_revocation_in_db(&self.db, token_id, reason, revoked_by).await?;
        self.revocations.revoke(rec.token_id.clone());
        self.tokens_revoked.fetch_add(1, Ordering::Relaxed);
        Ok(rec)
    }

    /// Submit a cryptographically signed [`SemanticCard::A2aApprovalDecision`].
    pub async fn submit_approval_decision(
        &self,
        card: &SemanticCard,
    ) -> std::result::Result<Value, ApprovalDecisionError> {
        let cfg = self.config_snapshot();
        if !self.active || !cfg.enabled {
            return Err(ApprovalDecisionError::new(
                StatusCode::FORBIDDEN,
                "capmail_disabled",
                "CAPMail is inactive (restricted to remote installs with [daemon].deployment_mode = \"remote\" and [capmail].enabled = true)",
            ));
        }

        let SemanticCard::A2aApprovalDecision {
            approval_id,
            requesting_token_id,
            args_sha256,
            decision,
            approver_email,
            note,
            expires_at: card_expires_at_str,
            webauthn_verified,
            ..
        } = card
        else {
            return Err(ApprovalDecisionError::new(
                StatusCode::BAD_REQUEST,
                "invalid_card_type",
                "expected SemanticCard::A2aApprovalDecision",
            ));
        };

        let approver_pubkey = lookup_trusted_approver_pubkey(&cfg, approver_email)?;

        let _guard = self.approval_lock.lock().await;
        let record_key = format!("{KV_APPROVAL_PREFIX}{approval_id}");
        let raw_record = self.db.get_kv(&record_key).await.map_err(|e| {
            ApprovalDecisionError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "storage_error",
                format!("failed to read approval record: {e}"),
            )
        })?;
        let Some(raw_val) = raw_record else {
            return Err(ApprovalDecisionError::new(
                StatusCode::NOT_FOUND,
                "approval_not_found",
                format!("no pending approval found for '{approval_id}'"),
            ));
        };
        let mut record: PendingApprovalRecord = serde_json::from_value(raw_val).map_err(|e| {
            ApprovalDecisionError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "corrupt_approval_record",
                format!("failed to decode approval record: {e}"),
            )
        })?;

        if record.consumed || record.status != "pending" {
            return Err(ApprovalDecisionError::new(
                StatusCode::CONFLICT,
                "approval_already_consumed",
                format!(
                    "approval '{}' has already been decided or consumed (status='{}')",
                    record.approval_id, record.status
                ),
            ));
        }

        if args_sha256 != &record.args_sha256 {
            return Err(ApprovalDecisionError::new(
                StatusCode::BAD_REQUEST,
                "approval_args_mismatch",
                "approval decision args_sha256 does not match pending request",
            ));
        }

        if requesting_token_id != &record.token_id {
            return Err(ApprovalDecisionError::new(
                StatusCode::FORBIDDEN,
                "approval_token_mismatch",
                "approval decision requesting_token_id does not match pending request",
            ));
        }

        if record.expires_at <= Utc::now() {
            return Err(ApprovalDecisionError::new(
                StatusCode::BAD_REQUEST,
                "approval_expired",
                "pending approval request has expired",
            ));
        }

        verify_approval_decision(
            &approver_pubkey,
            card,
            &cfg.node_domain,
            &record.approval_id,
            &record.token_id,
            &record.args_sha256,
            cfg.require_webauthn_for_approval,
        )
        .map_err(|e| map_verify_decision_error(&e.to_string()))?;

        let card_expires_at = DateTime::parse_from_rfc3339(card_expires_at_str)
            .ok()
            .map(|dt| dt.with_timezone(&Utc));

        let now = Utc::now();
        record.approver_email = Some(approver_email.trim().to_ascii_lowercase());
        record.webauthn_verified = Some(*webauthn_verified);
        record.decision_note = note.clone();
        record.decision_expires_at = card_expires_at;
        record.decided_at = Some(now);

        let mut token_revoked = false;
        match decision.as_str() {
            "approve" => {
                record.status = "approved".to_string();
            }
            "deny" => {
                record.status = "denied".to_string();
                record.consumed = true;
                record.consumed_at = Some(now);
                self.approvals_denied.fetch_add(1, Ordering::Relaxed);
            }
            "deny_and_revoke" => {
                record.status = "denied_and_revoke".to_string();
                record.consumed = true;
                record.consumed_at = Some(now);
                self.approvals_denied.fetch_add(1, Ordering::Relaxed);
                token_revoked = true;
            }
            other => {
                return Err(ApprovalDecisionError::new(
                    StatusCode::BAD_REQUEST,
                    "invalid_decision",
                    format!("unsupported decision '{other}'"),
                ));
            }
        }

        let updated_val = serde_json::to_value(&record).map_err(|e| {
            ApprovalDecisionError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "serialization_error",
                e.to_string(),
            )
        })?;
        self.db
            .set_kv(&record_key, &updated_val)
            .await
            .map_err(|e| {
                ApprovalDecisionError::new(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "storage_error",
                    format!("failed to persist approval decision: {e}"),
                )
            })?;

        if token_revoked {
            let reason = format!(
                "deny_and_revoke via CAPMail approval '{}'",
                record.approval_id
            );
            self.revoke_token(&record.token_id, Some(&reason), approver_email)
                .await
                .map_err(|e| {
                    ApprovalDecisionError::new(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "revocation_error",
                        format!("failed to revoke token '{}': {e}", record.token_id),
                    )
                })?;
        }

        Ok(json!({
            "ok": true,
            "approval_id": record.approval_id,
            "decision": decision,
            "status": record.status,
            "requesting_token_id": record.token_id,
            "token_revoked": token_revoked,
            "approver_email": record.approver_email,
            "webauthn_verified": record.webauthn_verified,
            "decided_at": record.decided_at,
        }))
    }

    async fn verify_and_consume_inline_decision(
        &self,
        cfg: &CapMailConfig,
        card: &SemanticCard,
        ctx: InlineDecisionContext<'_>,
    ) -> Result<RemoteApprovalVerdict> {
        let InlineDecisionContext {
            effective_token_id,
            effective_actor_id,
            tool,
            action_desc,
            args_sha256,
            args_sha256_without_aid,
        } = ctx;
        if !self.active || !cfg.enabled {
            return Err(MonarrError::Policy(
                "remote HITL approval required, but CAPMail is inactive (requires [daemon].deployment_mode = \"remote\" and [capmail].enabled = true)".into(),
            ));
        }

        let SemanticCard::A2aApprovalDecision {
            approval_id,
            requesting_token_id,
            args_sha256: card_digest,
            decision,
            approver_email,
            note,
            expires_at: card_expires_at_str,
            webauthn_verified,
            ..
        } = card
        else {
            return Err(MonarrError::Policy(
                "inline approval_decision must be an A2aApprovalDecision card".into(),
            ));
        };

        let approver_pubkey = lookup_trusted_approver_pubkey(cfg, approver_email)
            .map_err(|e| MonarrError::Policy(e.message))?;

        if requesting_token_id != effective_token_id {
            return Err(MonarrError::Policy(
                "inline approval_decision requesting_token_id does not match caller token".into(),
            ));
        }

        let matching_digest = if card_digest == args_sha256 {
            args_sha256
        } else if args_sha256_without_aid == Some(card_digest.as_str()) {
            card_digest.as_str()
        } else {
            return Err(MonarrError::Policy(
                "inline approval_decision args_sha256 does not match tool arguments".into(),
            ));
        };

        let record_key = format!("{KV_APPROVAL_PREFIX}{approval_id}");
        let existing_opt: Option<PendingApprovalRecord> = match self.db.get_kv(&record_key).await? {
            Some(v) => Some(
                serde_json::from_value(v)
                    .map_err(|e| MonarrError::Database(format!("corrupt approval record: {e}")))?,
            ),
            None => None,
        };

        if let Some(ref existing) = existing_opt {
            if existing.consumed
                || existing.status == "denied"
                || existing.status == "denied_and_revoke"
            {
                return Err(MonarrError::Policy(format!(
                    "approval '{approval_id}' has already been consumed or denied"
                )));
            }
            if existing.token_id != effective_token_id {
                return Err(MonarrError::Policy(
                    "approval record token_id mismatch".into(),
                ));
            }
            if existing.args_sha256 != matching_digest {
                return Err(MonarrError::Policy(
                    "approval record args_sha256 mismatch".into(),
                ));
            }
            if existing.expires_at <= Utc::now() {
                return Err(MonarrError::Policy(
                    "pending approval record has expired".into(),
                ));
            }
        }

        verify_approval_decision(
            &approver_pubkey,
            card,
            &cfg.node_domain,
            approval_id,
            effective_token_id,
            matching_digest,
            cfg.require_webauthn_for_approval,
        )
        .map_err(|e| MonarrError::Policy(format!("inline approval verification failed: {e}")))?;

        let now = Utc::now();
        let card_expires_at = DateTime::parse_from_rfc3339(card_expires_at_str)
            .ok()
            .map(|dt| dt.with_timezone(&Utc));

        let mut record = existing_opt.unwrap_or_else(|| PendingApprovalRecord {
            approval_id: approval_id.clone(),
            token_id: effective_token_id.to_string(),
            actor_id: effective_actor_id.to_string(),
            tool: tool.to_string(),
            action_desc: redact_capmail_detail(action_desc),
            args_sha256: matching_digest.to_string(),
            created_at: now,
            expires_at: card_expires_at.unwrap_or_else(|| now + ChronoDuration::seconds(60)),
            status: "pending".to_string(),
            consumed: false,
            approver_email: None,
            webauthn_verified: None,
            decision_note: None,
            decision_expires_at: card_expires_at,
            decided_at: None,
            consumed_at: None,
        });

        record.approver_email = Some(approver_email.trim().to_ascii_lowercase());
        record.webauthn_verified = Some(*webauthn_verified);
        record.decision_note = note.clone();
        record.decision_expires_at = card_expires_at;
        record.decided_at = Some(now);
        record.consumed = true;
        record.consumed_at = Some(now);

        match decision.as_str() {
            "approve" => {
                record.status = "approved".to_string();
                let val = serde_json::to_value(&record)
                    .map_err(|e| MonarrError::Internal(e.to_string()))?;
                self.db.set_kv(&record_key, &val).await?;
                self.approvals_granted.fetch_add(1, Ordering::Relaxed);
                Ok(RemoteApprovalVerdict::Approved {
                    approver_email: approver_email.trim().to_ascii_lowercase(),
                    webauthn_verified: *webauthn_verified,
                })
            }
            "deny" => {
                record.status = "denied".to_string();
                let val = serde_json::to_value(&record)
                    .map_err(|e| MonarrError::Internal(e.to_string()))?;
                self.db.set_kv(&record_key, &val).await?;
                self.approvals_denied.fetch_add(1, Ordering::Relaxed);
                Err(MonarrError::Policy(format!(
                    "remote approval denied by {}",
                    approver_email.trim().to_ascii_lowercase()
                )))
            }
            "deny_and_revoke" => {
                record.status = "denied_and_revoke".to_string();
                let val = serde_json::to_value(&record)
                    .map_err(|e| MonarrError::Internal(e.to_string()))?;
                self.db.set_kv(&record_key, &val).await?;
                self.approvals_denied.fetch_add(1, Ordering::Relaxed);
                let reason = format!("deny_and_revoke via inline approval '{approval_id}'");
                self.revoke_token(effective_token_id, Some(&reason), approver_email)
                    .await?;
                Err(MonarrError::Policy(format!(
                    "remote approval denied and token '{effective_token_id}' revoked"
                )))
            }
            other => Err(MonarrError::Policy(format!(
                "unsupported approval decision '{other}'"
            ))),
        }
    }

    async fn handle_explicit_approval_id(
        &self,
        approval_id: &str,
        effective_token_id: &str,
        tool: &str,
        expected_digest: &str,
    ) -> Result<RemoteApprovalVerdict> {
        let record_key = format!("{KV_APPROVAL_PREFIX}{approval_id}");
        let Some(raw_val) = self.db.get_kv(&record_key).await? else {
            return Err(MonarrError::Policy(format!(
                "unknown approval_id '{approval_id}'"
            )));
        };
        let mut record: PendingApprovalRecord = serde_json::from_value(raw_val)
            .map_err(|e| MonarrError::Database(format!("corrupt approval record: {e}")))?;

        if record.token_id != effective_token_id {
            return Err(MonarrError::Policy(
                "approval_id token_id does not match caller".into(),
            ));
        }
        if record.tool != tool || record.args_sha256 != expected_digest {
            return Err(MonarrError::Policy(
                "approval_id tool or args_sha256 does not match request".into(),
            ));
        }
        if record.consumed {
            return Err(MonarrError::Policy(format!(
                "approval '{approval_id}' has already been consumed"
            )));
        }
        if record.status == "denied" || record.status == "denied_and_revoke" {
            return Err(MonarrError::Policy(format!(
                "approval '{approval_id}' was denied"
            )));
        }
        let now = Utc::now();
        if record.expires_at <= now
            || record
                .decision_expires_at
                .is_some_and(|dec_exp| dec_exp <= now)
        {
            return Err(MonarrError::Policy(format!(
                "approval '{approval_id}' has expired"
            )));
        }

        if record.status == "approved" {
            record.consumed = true;
            record.consumed_at = Some(now);
            let updated_val =
                serde_json::to_value(&record).map_err(|e| MonarrError::Internal(e.to_string()))?;
            self.db.set_kv(&record_key, &updated_val).await?;
            self.approvals_granted.fetch_add(1, Ordering::Relaxed);
            return Ok(RemoteApprovalVerdict::Approved {
                approver_email: record.approver_email.unwrap_or_default(),
                webauthn_verified: record.webauthn_verified.unwrap_or(false),
            });
        }

        let remaining_secs = (record.expires_at - now).num_seconds().max(0) as u64;
        Ok(RemoteApprovalVerdict::Pending {
            payload: json!({
                "status": "pending_approval",
                "remote_approval_required": true,
                "approval_id": record.approval_id,
                "requesting_token_id": record.token_id,
                "tool": record.tool,
                "planned_action": record.action_desc,
                "args_sha256": record.args_sha256,
                "expires_at": record.expires_at.to_rfc3339(),
                "expires_in_secs": remaining_secs,
                "dispatched_to": Value::Null,
                "receipt_verified": false,
                "suggested_action": "Obtain a signed A2aApprovalDecision for this approval_id and args_sha256 via POST /api/v1/capmail/approvals/decision (or pass inline approval_decision) and re-invoke with identical tool arguments."
            }),
        })
    }

    async fn try_consume_persisted_approval(
        &self,
        approval_id: &str,
        effective_token_id: &str,
        tool: &str,
        expected_digest: &str,
    ) -> Result<Option<RemoteApprovalVerdict>> {
        let record_key = format!("{KV_APPROVAL_PREFIX}{approval_id}");
        let Some(raw_val) = self.db.get_kv(&record_key).await? else {
            return Ok(None);
        };
        let mut record: PendingApprovalRecord = serde_json::from_value(raw_val)
            .map_err(|e| MonarrError::Database(format!("corrupt approval record: {e}")))?;

        if record.token_id != effective_token_id
            || record.tool != tool
            || record.args_sha256 != expected_digest
        {
            return Ok(None);
        }

        let now = Utc::now();
        let unexpired = record.expires_at > now
            && record
                .decision_expires_at
                .is_none_or(|dec_exp| dec_exp > now);
        if record.status == "approved" && !record.consumed && unexpired {
            record.consumed = true;
            record.consumed_at = Some(now);
            let updated_val =
                serde_json::to_value(&record).map_err(|e| MonarrError::Internal(e.to_string()))?;
            self.db.set_kv(&record_key, &updated_val).await?;
            self.approvals_granted.fetch_add(1, Ordering::Relaxed);
            return Ok(Some(RemoteApprovalVerdict::Approved {
                approver_email: record.approver_email.unwrap_or_default(),
                webauthn_verified: record.webauthn_verified.unwrap_or(false),
            }));
        }

        Ok(None)
    }

    /// Deliver a [`SemanticCard`] to `recipient` via [`CapMailBridgeClient`] using pinned peer
    /// identity (or verified key rotation), returning `(receipt_verified, dispatch_error)`.
    async fn deliver_card_to_peer(
        &self,
        cfg: &CapMailConfig,
        recipient: &str,
        card: &SemanticCard,
        knock_reason: &str,
    ) -> (bool, Option<String>) {
        let Some(raw_base_url) = cfg
            .muddle_base_url
            .as_ref()
            .filter(|s| !s.trim().is_empty())
        else {
            return (false, Some("muddle_base_url not configured".into()));
        };
        let Some(pinned_pk) = cfg
            .muddle_server_pubkey_b64
            .as_ref()
            .filter(|s| !s.trim().is_empty())
        else {
            return (
                false,
                Some(
                    "muddle_server_pubkey_b64 not configured (run 'monarr-bt capmail probe')"
                        .into(),
                ),
            );
        };
        let Some((_, domain)) = recipient.trim().split_once('@') else {
            return (false, Some("invalid CAPMail recipient address".into()));
        };

        let bridge_cfg = CapMailBridgeConfig {
            allow_private_endpoints: cfg.allow_private_endpoints,
            max_outbound_pow_bits: cfg.max_outbound_pow_bits.min(MAX_OUTBOUND_POW_BITS),
            ..Default::default()
        };
        let client = match CapMailBridgeClient::new(bridge_cfg) {
            Ok(c) => c,
            Err(e) => {
                return (
                    false,
                    Some(redact_capmail_detail(&format!(
                        "CAPMail client init failed: {e}"
                    ))),
                );
            }
        };

        let base_trimmed = raw_base_url.trim().trim_end_matches('/').to_string();
        let pinned_trimmed = pinned_pk.trim().to_string();

        let peer = {
            let cached = {
                let guard = self.cached_peer.lock().await;
                guard
                    .as_ref()
                    .filter(|(b, p, _)| b == &base_trimmed && p == &pinned_trimmed)
                    .map(|(_, _, peer)| peer.clone())
            };
            if let Some(p) = cached {
                p
            } else {
                match client
                    .probe_peer(domain, Some(&base_trimmed), Some(&pinned_trimmed))
                    .await
                {
                    Ok(discovered) => {
                        let pinned_peer = PinnedCapMailPeer::from_discovered(&discovered);
                        *self.cached_peer.lock().await = Some((
                            base_trimmed.clone(),
                            pinned_trimmed.clone(),
                            pinned_peer.clone(),
                        ));
                        pinned_peer
                    }
                    Err(e) => {
                        return (
                            false,
                            Some(redact_capmail_detail(&format!(
                                "CAPMail peer probe failed: {e}"
                            ))),
                        );
                    }
                }
            }
        };

        let mail_capability = match parse_optional_mail_capability(cfg) {
            Ok(cap) => cap,
            Err(e) => {
                return (
                    false,
                    Some(redact_capmail_detail(&format!(
                        "invalid muddle_capability_token_json: {e}"
                    ))),
                );
            }
        };

        let sender = format!("monarr-bt@{}", cfg.node_domain);
        let knock = if mail_capability.is_none() {
            Some(knock_reason.to_string())
        } else {
            None
        };

        match client
            .deliver_card_with_rollover(
                &peer,
                &sender,
                recipient.trim(),
                card,
                mail_capability,
                knock,
                None,
            )
            .await
        {
            Ok((_receipt, maybe_rotated)) => {
                if let Some(rotated) = maybe_rotated {
                    *self.cached_peer.lock().await =
                        Some((base_trimmed, rotated.identity_pubkey_b64.clone(), rotated));
                }
                (true, None)
            }
            Err(e) => (
                false,
                Some(redact_capmail_detail(&format!(
                    "CAPMail delivery failed: {e}"
                ))),
            ),
        }
    }

    #[cfg(all(test, not(feature = "bt-public-bench")))]
    pub async fn probe_muddle_peer(
        &self,
        domain_override: Option<&str>,
        base_url_override: Option<&str>,
        pinned_pubkey_override: Option<&str>,
        allow_private_override: bool,
    ) -> Result<DiscoveredCapMailPeer> {
        let cfg = self.config_snapshot();
        probe_muddle_peer_with_config(
            &cfg,
            domain_override,
            base_url_override,
            pinned_pubkey_override,
            allow_private_override,
        )
        .await
    }

    pub async fn status_snapshot(&self) -> CapMailStatusSnapshot {
        let cfg = self.config_snapshot();
        let active = self.is_active();
        let revoked_count = if active {
            load_revoked_index(&self.db)
                .await
                .map(|v| v.len())
                .unwrap_or(0)
        } else {
            0
        };
        let (key_permissions_ok, key_mode) = if active || self.key_path.exists() {
            inspect_key_file_permissions(&self.key_path)
        } else {
            (true, None)
        };
        let alert_state = self
            .alert_state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();

        CapMailStatusSnapshot {
            enabled: active,
            node_domain: cfg.node_domain,
            identity_public_key_b64: self.public_key_b64(),
            key_path: self.key_path.display().to_string(),
            key_permissions_ok,
            key_mode,
            muddle_base_url: cfg
                .muddle_base_url
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .map(redact_capmail_detail),
            muddle_server_pubkey_b64: cfg
                .muddle_server_pubkey_b64
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .map(str::to_string),
            muddle_capability_configured: cfg
                .muddle_capability_token_json
                .as_ref()
                .is_some_and(|s| !s.expose_secret().trim().is_empty()),
            alert_recipient: cfg
                .alert_recipient
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .map(str::to_string),
            approval_recipient: cfg
                .approval_recipient
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .map(str::to_string),
            trusted_approvers_count: cfg.trusted_approvers.len(),
            trusted_approver_emails: cfg.trusted_approvers.keys().cloned().collect(),
            require_remote_approval_for_destructive: cfg.require_remote_approval_for_destructive,
            require_webauthn_for_approval: cfg.require_webauthn_for_approval,
            alert_cooldown_secs: cfg.alert_cooldown_secs,
            approval_ttl_secs: cfg.approval_ttl_secs,
            max_outbound_pow_bits: cfg.max_outbound_pow_bits,
            allow_private_endpoints: cfg.allow_private_endpoints,
            revoked_tokens_count: revoked_count,
            counters: self.counters_snapshot(),
            last_alert_at: alert_state.last_alert_at,
            last_alert_ok: alert_state.last_alert_ok,
            last_alert_error: alert_state.last_alert_error,
        }
    }

    /// Process a single [`MonarrEvent`] against the alert filter, redaction, and per-subject
    /// cooldown, returning `true` if delivery was attempted.
    pub async fn handle_event(&self, event: &MonarrEvent) -> bool {
        let Some((event_kind, subject_key, raw_subject, raw_body)) = format_actionable_event(event)
        else {
            return false;
        };

        let cfg = self.config_snapshot();
        if !self.active || !cfg.enabled {
            return false;
        }
        let Some(rcpt) = cfg
            .alert_recipient
            .as_ref()
            .filter(|s| !s.trim().is_empty())
        else {
            return false;
        };
        if cfg
            .muddle_base_url
            .as_deref()
            .is_none_or(|u| u.trim().is_empty())
        {
            return false;
        }

        if cfg.alert_cooldown_secs > 0 {
            let cooldown = Duration::from_secs(cfg.alert_cooldown_secs);
            let now = Instant::now();
            let mut guard = self.alert_cooldowns.lock().await;
            let key = (event_kind.to_string(), subject_key);
            if let Some(last) = guard.get(&key) {
                if now.saturating_duration_since(*last) < cooldown {
                    self.alerts_suppressed_cooldown
                        .fetch_add(1, Ordering::Relaxed);
                    return false;
                }
            }
            if guard.len() >= MAX_COOLDOWN_ENTRIES {
                guard.retain(|_, ts| now.saturating_duration_since(*ts) < cooldown);
            }
            guard.insert(key, now);
        }

        let card = SemanticCard::Markdown {
            subject: Some(redact_capmail_detail(&raw_subject)),
            text: redact_capmail_detail(&raw_body),
        };
        let (ok, err_opt) = self
            .deliver_card_to_peer(&cfg, rcpt, &card, "monarr-bt operational alert")
            .await;

        let now_utc = Utc::now();
        {
            let mut state = self.alert_state.write().unwrap_or_else(|e| e.into_inner());
            state.last_alert_at = Some(now_utc);
            state.last_alert_ok = Some(ok);
            state.last_alert_error = err_opt.as_deref().map(redact_capmail_detail);
        }
        if ok {
            self.alerts_sent.fetch_add(1, Ordering::Relaxed);
        } else {
            self.alerts_failed.fetch_add(1, Ordering::Relaxed);
            if let Some(err) = err_opt {
                warn!(error = %err, "CAPMail event alert delivery failed");
            }
        }
        true
    }

    pub fn spawn_event_alert_bridge(
        self: &Arc<Self>,
        mut rx: broadcast::Receiver<MonarrEvent>,
        cancel: CancellationToken,
    ) -> tokio::task::JoinHandle<()> {
        if !self.active {
            return tokio::spawn(async {});
        }
        let runtime = Arc::clone(self);
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    recv = rx.recv() => {
                        match recv {
                            Ok(ev) => {
                                let _ = runtime.handle_event(&ev).await;
                            }
                            Err(broadcast::error::RecvError::Lagged(skipped)) => {
                                warn!(skipped, "CAPMail alert bridge lagged on EventBus");
                            }
                            Err(broadcast::error::RecvError::Closed) => break,
                        }
                    }
                }
            }
        })
    }
}

#[async_trait]
impl RemoteApprovalGate for CapMailRuntime {
    fn requires_remote_approval_by_default(&self) -> bool {
        self.is_active()
            && self
                .cfg
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .require_remote_approval_for_destructive
    }

    async fn request_or_verify_approval(
        &self,
        req: RemoteApprovalCheck,
    ) -> Result<RemoteApprovalVerdict> {
        let cfg = self.config_snapshot();
        let effective_token_id = if req.token_id.trim().is_empty() {
            "operator".to_string()
        } else {
            req.token_id.trim().to_string()
        };
        let effective_actor_id = if req.actor_id.trim().is_empty() {
            "operator".to_string()
        } else {
            req.actor_id.trim().to_string()
        };

        let args_sha256 = canonical_args_sha256(&req.tool, &req.args);
        let args_sha256_without_aid = req
            .args
            .as_object()
            .filter(|obj| obj.contains_key("approval_id"))
            .map(|obj| {
                let mut stripped = obj.clone();
                stripped.remove("approval_id");
                canonical_args_sha256(&req.tool, &Value::Object(stripped))
            });

        let _guard = self.approval_lock.lock().await;

        if let Some(inline_val) = req.args.get("approval_decision").filter(|v| !v.is_null()) {
            let card: SemanticCard = serde_json::from_value(inline_val.clone()).map_err(|e| {
                MonarrError::Policy(format!("invalid inline approval_decision payload: {e}"))
            })?;
            return self
                .verify_and_consume_inline_decision(
                    &cfg,
                    &card,
                    InlineDecisionContext {
                        effective_token_id: &effective_token_id,
                        effective_actor_id: &effective_actor_id,
                        tool: &req.tool,
                        action_desc: &req.action_desc,
                        args_sha256: &args_sha256,
                        args_sha256_without_aid: args_sha256_without_aid.as_deref(),
                    },
                )
                .await;
        }

        if let Some(explicit_aid) = req
            .args
            .get("approval_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let expected = args_sha256_without_aid.as_deref().unwrap_or(&args_sha256);
            return self
                .handle_explicit_approval_id(explicit_aid, &effective_token_id, &req.tool, expected)
                .await;
        }

        let digest_key =
            format!("{KV_APPROVAL_BY_DIGEST_PREFIX}{effective_token_id}:{args_sha256}");
        if let Some(Value::String(indexed_aid)) = self.db.get_kv(&digest_key).await? {
            if let Some(verdict) = self
                .try_consume_persisted_approval(
                    &indexed_aid,
                    &effective_token_id,
                    &req.tool,
                    &args_sha256,
                )
                .await?
            {
                return Ok(verdict);
            }
        }

        if !self.active || !cfg.enabled {
            return Err(MonarrError::Policy(
                "remote HITL approval required, but CAPMail is inactive (requires [daemon].deployment_mode = \"remote\" and [capmail].enabled = true)".into(),
            ));
        }

        let now = Utc::now();
        let expires_at = now + ChronoDuration::seconds(cfg.approval_ttl_secs as i64);
        let approval_id = format!("apr-{}", random_hex_16());
        let redacted_action_desc = redact_capmail_detail(&req.action_desc);
        let redacted_message = redact_capmail_detail(&req.message);
        let summary = redact_capmail_detail(&format!(
            "Approval requested for tool '{}' ({}) by '{}' [node={} args_sha256={}] — {}",
            req.tool,
            redacted_action_desc,
            effective_actor_id,
            cfg.node_domain,
            args_sha256,
            redacted_message
        ));

        let record = PendingApprovalRecord {
            approval_id: approval_id.clone(),
            token_id: effective_token_id.clone(),
            actor_id: effective_actor_id.clone(),
            tool: req.tool.clone(),
            action_desc: redacted_action_desc.clone(),
            args_sha256: args_sha256.clone(),
            created_at: now,
            expires_at,
            status: "pending".to_string(),
            consumed: false,
            approver_email: None,
            webauthn_verified: None,
            decision_note: None,
            decision_expires_at: None,
            decided_at: None,
            consumed_at: None,
        };
        let record_val =
            serde_json::to_value(&record).map_err(|e| MonarrError::Internal(e.to_string()))?;
        self.db
            .set_kv(&format!("{KV_APPROVAL_PREFIX}{approval_id}"), &record_val)
            .await?;
        self.db
            .set_kv(&digest_key, &Value::String(approval_id.clone()))
            .await?;

        let mut dispatched_to: Option<String> = None;
        let mut receipt_verified = false;
        let mut dispatch_error: Option<String> = None;

        if let (Some(base_url), Some(rcpt)) = (
            cfg.muddle_base_url
                .as_deref()
                .filter(|s| !s.trim().is_empty()),
            cfg.approval_recipient
                .as_deref()
                .filter(|s| !s.trim().is_empty()),
        ) {
            let _ = base_url;
            let card = SemanticCard::A2aApprovalRequest {
                task_id: approval_id.clone(),
                summary: summary.clone(),
                requested_scope: format!(
                    "tool:{} token:{} args_sha256:{}",
                    req.tool, effective_token_id, args_sha256
                ),
            };
            let (ok, err_opt) = self
                .deliver_card_to_peer(&cfg, rcpt, &card, "monarr-bt HITL approval request")
                .await;
            receipt_verified = ok;
            if ok {
                dispatched_to = Some(rcpt.trim().to_string());
            } else {
                dispatch_error = err_opt;
            }
        }

        self.approvals_requested.fetch_add(1, Ordering::Relaxed);

        let mut payload = json!({
            "status": "pending_approval",
            "remote_approval_required": true,
            "approval_id": approval_id,
            "requesting_token_id": effective_token_id,
            "tool": req.tool,
            "planned_action": redacted_action_desc,
            "args_sha256": args_sha256,
            "expires_at": expires_at.to_rfc3339(),
            "expires_in_secs": cfg.approval_ttl_secs,
            "dispatched_to": dispatched_to,
            "receipt_verified": receipt_verified,
            "message": summary,
            "suggested_action": "Obtain a signed A2aApprovalDecision for this approval_id and args_sha256 via POST /api/v1/capmail/approvals/decision (or pass inline approval_decision) and re-invoke with identical tool arguments."
        });
        if let Some(err) = dispatch_error {
            if let Some(obj) = payload.as_object_mut() {
                obj.insert("dispatch_error".into(), Value::String(err));
            }
        }

        Ok(RemoteApprovalVerdict::Pending { payload })
    }
}

struct InlineDecisionContext<'a> {
    effective_token_id: &'a str,
    effective_actor_id: &'a str,
    tool: &'a str,
    action_desc: &'a str,
    args_sha256: &'a str,
    args_sha256_without_aid: Option<&'a str>,
}

pub struct PresetClaimOptions {
    pub preset: CapabilityPreset,
    pub token_id: String,
    pub parent_token_id: Option<String>,
    pub issuer_domain: String,
    pub subject: String,
    pub ttl_secs: u64,
    pub override_tools: Option<Vec<String>>,
    pub override_http_scopes: Option<Vec<String>>,
    pub override_download_roots: Option<Vec<PathBuf>>,
    pub override_allow_destructive: Option<bool>,
    pub require_remote_hitl: bool,
}

pub fn build_preset_claims(opts: PresetClaimOptions) -> Result<ControlCapabilityClaims> {
    let PresetClaimOptions {
        preset,
        token_id,
        parent_token_id,
        issuer_domain,
        subject,
        ttl_secs,
        override_tools,
        override_http_scopes,
        override_download_roots,
        override_allow_destructive,
        require_remote_hitl,
    } = opts;
    if ttl_secs == 0 {
        return Err(MonarrError::Config("ttl_secs must be >= 1".into()));
    }
    let readonly_tools: Vec<String> = [
        "monarr_status",
        "monarr_modules_list",
        "monarr_config_get",
        "monarr_arr_discover",
        "monarr_transition_status",
        "monarr_transition_discover",
        "monarr_transition_parity",
        "monarr_transfers_list",
        "monarr_diagnose_transfer",
        "monarr_queue_list",
        "monarr_blocklist_list",
        "monarr_transfer_inspect",
        "monarr_transfer_pieces",
        "monarr_bt_telemetry",
        "monarr_bt_telemetry_windows",
        "monarr_bt_diagnose",
        "monarr_bt_dials_get",
        "monarr_bt_banned_ips",
        "monarr_bt_categories_tags",
    ]
    .into_iter()
    .map(str::to_string)
    .collect();

    let (default_tools, default_http_scopes, default_destructive) = match preset {
        CapabilityPreset::ReadOnly => (
            readonly_tools,
            vec!["read".to_string(), "mcp".to_string()],
            false,
        ),
        CapabilityPreset::Arr => {
            let mut tools = readonly_tools;
            tools.extend(
                [
                    "monarr_transfer_add",
                    "monarr_transfer_control",
                    "monarr_transfer_reannounce",
                    "monarr_queue_hygiene",
                ]
                .into_iter()
                .map(str::to_string),
            );
            (
                tools,
                vec!["read".to_string(), "arr".to_string(), "mcp".to_string()],
                false,
            )
        }
        CapabilityPreset::CrossSeed => {
            let mut tools = readonly_tools;
            tools.extend(
                [
                    "monarr_transfer_add",
                    "monarr_transfer_control",
                    "monarr_transfer_reannounce",
                ]
                .into_iter()
                .map(str::to_string),
            );
            (
                tools,
                vec![
                    "read".to_string(),
                    "cross-seed".to_string(),
                    "mcp".to_string(),
                ],
                false,
            )
        }
        CapabilityPreset::Operator => (vec!["*".to_string()], vec!["*".to_string()], true),
    };

    let now = Utc::now();
    let clamped_ttl = ttl_secs.min(365 * 24 * 3600) as i64;
    Ok(ControlCapabilityClaims {
        token_id,
        parent_token_id,
        issuer_domain,
        subject,
        preset: Some(preset),
        allowed_tools: override_tools.unwrap_or(default_tools),
        allowed_http_scopes: override_http_scopes.unwrap_or(default_http_scopes),
        allowed_download_roots: override_download_roots.unwrap_or_default(),
        allow_destructive: override_allow_destructive.unwrap_or(default_destructive),
        require_remote_hitl,
        issued_at: now,
        expires_at: now + ChronoDuration::seconds(clamped_ttl),
    })
}

pub async fn probe_muddle_peer_with_config(
    cfg: &CapMailConfig,
    domain_override: Option<&str>,
    base_url_override: Option<&str>,
    pinned_pubkey_override: Option<&str>,
    allow_private_override: bool,
) -> Result<DiscoveredCapMailPeer> {
    let base_url = base_url_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            cfg.muddle_base_url
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        });

    let domain = domain_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            cfg.approval_recipient
                .as_deref()
                .or(cfg.alert_recipient.as_deref())
                .and_then(|r| r.trim().split_once('@').map(|(_, d)| d.to_string()))
        })
        .or_else(|| {
            base_url
                .as_deref()
                .and_then(|u| url::Url::parse(u).ok())
                .and_then(|u| u.host_str().map(str::to_string))
        })
        .ok_or_else(|| {
            MonarrError::Config(
                "unable to determine CAPMail peer domain; pass --domain or configure [capmail].muddle_base_url"
                    .into(),
            )
        })?;

    let pinned_pk = pinned_pubkey_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            cfg.muddle_server_pubkey_b64
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        });

    let client = CapMailBridgeClient::new(CapMailBridgeConfig {
        allow_private_endpoints: cfg.allow_private_endpoints || allow_private_override,
        max_outbound_pow_bits: cfg.max_outbound_pow_bits.min(MAX_OUTBOUND_POW_BITS),
        ..Default::default()
    })
    .map_err(|e| MonarrError::Config(format!("failed to build CAPMail client: {e}")))?;

    client
        .probe_peer(&domain, base_url.as_deref(), pinned_pk.as_deref())
        .await
        .map_err(|e| MonarrError::Network(redact_capmail_detail(&e.to_string())))
}

pub fn random_hex_16() -> String {
    let mut buf = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut buf);
    hex::encode(buf)
}

pub async fn load_revoked_index(db: &Database) -> Result<Vec<String>> {
    let Some(val) = db.get_kv(KV_REVOKED_INDEX).await? else {
        return Ok(Vec::new());
    };
    serde_json::from_value(val)
        .map_err(|e| MonarrError::Database(format!("corrupt capmail:revoked_index: {e}")))
}

pub async fn persist_revocation_in_db(
    db: &Database,
    token_id: &str,
    reason: Option<&str>,
    revoked_by: &str,
) -> Result<RevocationRecord> {
    let tid = token_id.trim();
    if tid.is_empty()
        || tid != token_id
        || tid.len() > MAX_TOKEN_ID_LEN
        || tid
            .chars()
            .any(|c| c.is_control() || c.is_ascii_whitespace())
    {
        return Err(MonarrError::Parse("invalid token_id for revocation".into()));
    }

    let rec = RevocationRecord {
        token_id: tid.to_string(),
        reason: reason
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(redact_capmail_detail),
        revoked_at: Utc::now(),
        revoked_by: revoked_by.trim().to_string(),
    };
    let rec_val = serde_json::to_value(&rec).map_err(|e| MonarrError::Internal(e.to_string()))?;
    db.set_kv(&format!("{KV_REVOKED_PREFIX}{tid}"), &rec_val)
        .await?;

    let mut index = load_revoked_index(db).await?;
    if !index.iter().any(|existing| existing == tid) {
        index.push(tid.to_string());
        let idx_val =
            serde_json::to_value(&index).map_err(|e| MonarrError::Internal(e.to_string()))?;
        db.set_kv(KV_REVOKED_INDEX, &idx_val).await?;
    }
    Ok(rec)
}

pub fn inspect_key_file_permissions(path: &Path) -> (bool, Option<String>) {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return (false, None);
    };
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return (false, Some("non-regular-or-symlink".to_string()));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = meta.permissions().mode() & 0o777;
        ((mode & 0o077) == 0, Some(format!("{mode:04o}")))
    }
    #[cfg(not(unix))]
    {
        (true, None)
    }
}

fn parse_optional_mail_capability(cfg: &CapMailConfig) -> Result<Option<SignedCapabilityToken>> {
    let Some(ref secret) = cfg.muddle_capability_token_json else {
        return Ok(None);
    };
    let raw = Zeroizing::new(secret.expose_secret().trim().to_string());
    if raw.is_empty() {
        return Ok(None);
    }
    let parsed: SignedCapabilityToken = serde_json::from_str(&raw)
        .map_err(|e| MonarrError::Config(format!("invalid muddle_capability_token_json: {e}")))?;
    Ok(Some(parsed))
}

fn lookup_trusted_approver_pubkey(
    cfg: &CapMailConfig,
    approver_email: &str,
) -> std::result::Result<[u8; 32], ApprovalDecisionError> {
    let normalized = approver_email.trim();
    if normalized.is_empty() {
        return Err(ApprovalDecisionError::new(
            StatusCode::FORBIDDEN,
            "untrusted_approver",
            "approval decision missing approver_email",
        ));
    }
    let Some((_, pubkey_b64)) = cfg
        .trusted_approvers
        .iter()
        .find(|(email, _)| email.trim().eq_ignore_ascii_case(normalized))
    else {
        return Err(ApprovalDecisionError::new(
            StatusCode::FORBIDDEN,
            "untrusted_approver",
            format!("approver '{normalized}' is not in [capmail].trusted_approvers"),
        ));
    };
    decode_ed25519_pubkey_b64(pubkey_b64).map_err(|e| {
        ApprovalDecisionError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "invalid_trusted_approver_key",
            format!("configured key for '{normalized}' is invalid: {e}"),
        )
    })
}

fn map_verify_decision_error(msg: &str) -> ApprovalDecisionError {
    if msg.contains("WebAuthn") {
        ApprovalDecisionError::new(StatusCode::FORBIDDEN, "webauthn_required", msg)
    } else if msg.contains("expired") {
        ApprovalDecisionError::new(StatusCode::BAD_REQUEST, "approval_expired", msg)
    } else if msg.contains("signature") {
        ApprovalDecisionError::new(StatusCode::UNAUTHORIZED, "invalid_signature", msg)
    } else {
        ApprovalDecisionError::new(StatusCode::BAD_REQUEST, "approval_verification_failed", msg)
    }
}

fn format_actionable_event(event: &MonarrEvent) -> Option<(&'static str, String, String, String)> {
    match event {
        MonarrEvent::GuardianAction {
            info_hash,
            action,
            dry_run,
            reason,
            at,
        } => {
            let subject_key = info_hash.to_ascii_lowercase();
            let subj = format!("[monarr-bt] Guardian action: {action} ({subject_key})");
            let body = format!(
                "**Guardian Action**\n- Info hash: `{subject_key}`\n- Action: `{action}` (dry_run={dry_run})\n- Reason: {reason}\n- At: {}",
                at.to_rfc3339()
            );
            Some(("guardian_action", subject_key, subj, body))
        }
        MonarrEvent::ReleaseBlocklisted {
            info_hash,
            catalog_item_id,
            release_title,
            reason,
            at,
        } => {
            let subject_key = info_hash.to_ascii_lowercase();
            let subj = format!("[monarr-bt] Release blocklisted: {release_title}");
            let body = format!(
                "**Release Blocklisted**\n- Title: {release_title}\n- Info hash: `{subject_key}`\n- Catalog item: {}\n- Reason: {reason}\n- At: {}",
                catalog_item_id.as_deref().unwrap_or("none"),
                at.to_rfc3339()
            );
            Some(("release_blocklisted", subject_key, subj, body))
        }
        MonarrEvent::TransferCompleted {
            info_hash,
            name,
            backend,
            save_path,
            at,
        } => {
            let subject_key = info_hash.to_ascii_lowercase();
            let subj = format!("[monarr-bt] Transfer completed: {name}");
            let body = format!(
                "**Transfer Completed**\n- Name: {name}\n- Info hash: `{subject_key}`\n- Backend: `{backend:?}`\n- Save path: `{}`\n- At: {}",
                save_path.display(),
                at.to_rfc3339()
            );
            Some(("transfer_completed", subject_key, subj, body))
        }
        MonarrEvent::ModuleStateChanged {
            module,
            state,
            detail,
            at,
        } if matches!(state, ModuleState::Failed | ModuleState::Degraded) => {
            let subject_key = module.as_str().to_string();
            let subj = format!("[monarr-bt] Module error: {subject_key} ({state:?})");
            let body = format!(
                "**Module State Error**\n- Module: `{subject_key}`\n- State: `{state:?}`\n- Detail: {}\n- At: {}",
                detail.as_deref().unwrap_or("none"),
                at.to_rfc3339()
            );
            Some(("module_error", subject_key, subj, body))
        }
        _ => None,
    }
}
