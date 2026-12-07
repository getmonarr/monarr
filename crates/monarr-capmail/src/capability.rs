//! Scoped, attenuable control-plane capability tokens (`cap1.<base64url>`).

use crate::keys::{verify_ed25519_bytes, DaemonEd25519Key};
use crate::MAX_ATTENUATIONS;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64URL, Engine as _};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};
use std::sync::RwLock;

/// Wire prefix for serialized [`SignedControlCapability`] tokens.
pub const CAP_TOKEN_PREFIX: &str = "cap1.";

/// Hard maximum encoded token length (`16 KiB`) accepted by [`encode_cap_token`] and [`decode_cap_token`].
pub const MAX_CAP_TOKEN_BYTES: usize = 16 * 1024;

const CONTROL_CAP_DOMAIN_TAG: &str = "monarr.bt.cap.v1";
const MAX_TOKEN_ID_LEN: usize = 256;
const MAX_IDENTITY_LEN: usize = 254;

/// High-level preset template characterizing a control-plane capability role.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityPreset {
    ReadOnly,
    Arr,
    CrossSeed,
    Operator,
}

/// Base signed claims for a Monarr control-plane capability token.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControlCapabilityClaims {
    pub token_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_token_id: Option<String>,
    pub issuer_domain: String,
    pub subject: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset: Option<CapabilityPreset>,
    pub allowed_tools: Vec<String>,
    pub allowed_http_scopes: Vec<String>,
    pub allowed_download_roots: Vec<PathBuf>,
    pub allow_destructive: bool,
    pub require_remote_hitl: bool,
    pub issued_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
}

/// Issuer-signed monotone narrowing step appended to a [`SignedControlCapability`].
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ControlAttenuation {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restrict_tools: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restrict_http_scopes: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restrict_download_roots: Option<Vec<PathBuf>>,
    #[serde(default)]
    pub deny_destructive: bool,
    #[serde(default)]
    pub force_remote_hitl: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<DateTime<Utc>>,
}

/// Signed, attenuable control-plane capability token.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedControlCapability {
    pub claims: ControlCapabilityClaims,
    #[serde(default)]
    pub attenuations: Vec<ControlAttenuation>,
    pub signature_b64: String,
}

/// Effective intersection of [`ControlCapabilityClaims`] and all [`ControlAttenuation`] steps.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectiveControlScope {
    pub allowed_tools: Vec<String>,
    pub allowed_http_scopes: Vec<String>,
    pub allowed_download_roots: Vec<PathBuf>,
    pub allow_destructive: bool,
    pub require_remote_hitl: bool,
    pub expires_at: DateTime<Utc>,
    #[serde(skip)]
    download_paths_denied: bool,
}

impl EffectiveControlScope {
    /// Return `true` when `tool` is allowed by `allowed_tools` (`"*"` or exact tool name match).
    pub fn permits_tool(&self, tool: &str) -> bool {
        let t = tool.trim();
        !t.is_empty() && self.allowed_tools.iter().any(|a| a == "*" || a == t)
    }

    /// Return `true` when `scope` is allowed by `allowed_http_scopes` (`"*"` or exact match).
    pub fn permits_http_scope(&self, scope: &str) -> bool {
        let s = scope.trim();
        !s.is_empty()
            && self
                .allowed_http_scopes
                .iter()
                .any(|a| a == "*" || a.eq_ignore_ascii_case(s))
    }

    /// Return `true` when `path` is permitted by `allowed_download_roots`.
    ///
    /// Empty `allowed_download_roots` imposes no root restriction unless an attenuation
    /// intersection collapsed to empty (`download_paths_denied`), in which case all paths
    /// are denied fail-closed.
    pub fn permits_download_path(&self, path: &Path) -> bool {
        if self.download_paths_denied {
            return false;
        }
        if self.allowed_download_roots.is_empty() {
            return true;
        }
        let Ok(norm) = normalize_absolute_no_parent(path) else {
            return false;
        };
        self.allowed_download_roots
            .iter()
            .any(|root| norm.starts_with(root))
    }
}

/// Machine-readable capability verification and attenuation error.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CapabilityError {
    #[error("capability malformed: {0}")]
    Malformed(String),
    #[error("capability signature invalid: {0}")]
    SignatureInvalid(String),
    #[error("capability expired: {0}")]
    Expired(String),
    #[error("capability revoked: {0}")]
    Revoked(String),
    #[error("capability parent revoked: {0}")]
    ParentRevoked(String),
    #[error("capability scope denied: {0}")]
    ScopeDenied(String),
}

impl CapabilityError {
    /// Return the stable machine-readable error code string.
    pub const fn code(&self) -> &'static str {
        match self {
            Self::Malformed(_) => "capability_malformed",
            Self::SignatureInvalid(_) => "capability_signature_invalid",
            Self::Expired(_) => "capability_expired",
            Self::Revoked(_) => "capability_revoked",
            Self::ParentRevoked(_) => "capability_parent_revoked",
            Self::ScopeDenied(_) => "capability_scope_denied",
        }
    }
}

/// Synchronous, fail-closed revocation oracle checked for both `token_id` and `parent_token_id`.
pub trait RevocationChecker: Send + Sync {
    /// Return `Ok(true)` if `token_id` has been revoked. Any `Err` fails closed as revoked.
    fn is_token_revoked(&self, token_id: &str) -> Result<bool, String>;
}

/// Revocation checker reporting no revoked tokens (intended for unit tests or stateless checks).
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopRevocationChecker;

impl RevocationChecker for NoopRevocationChecker {
    fn is_token_revoked(&self, _token_id: &str) -> Result<bool, String> {
        Ok(false)
    }
}

/// Thread-safe in-memory revocation set.
#[derive(Debug, Default)]
pub struct InMemoryRevocationChecker {
    revoked: RwLock<HashSet<String>>,
}

impl InMemoryRevocationChecker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn revoke(&self, token_id: impl Into<String>) {
        let mut guard = self.revoked.write().unwrap_or_else(|e| e.into_inner());
        guard.insert(token_id.into());
    }
}

impl RevocationChecker for InMemoryRevocationChecker {
    fn is_token_revoked(&self, token_id: &str) -> Result<bool, String> {
        let guard = self
            .revoked
            .read()
            .map_err(|_| "revocation store lock poisoned".to_string())?;
        Ok(guard.contains(token_id))
    }
}

fn validate_claims(claims: &ControlCapabilityClaims) -> Result<(), CapabilityError> {
    let tid = claims.token_id.trim();
    if tid.is_empty()
        || tid != claims.token_id
        || tid.len() > MAX_TOKEN_ID_LEN
        || tid
            .chars()
            .any(|c| c.is_control() || c.is_ascii_whitespace())
    {
        return Err(CapabilityError::Malformed("invalid token_id".into()));
    }
    if let Some(ref pid) = claims.parent_token_id {
        let pt = pid.trim();
        if pt.is_empty()
            || pt != pid
            || pt.len() > MAX_TOKEN_ID_LEN
            || pt
                .chars()
                .any(|c| c.is_control() || c.is_ascii_whitespace())
        {
            return Err(CapabilityError::Malformed("invalid parent_token_id".into()));
        }
        if pt == tid {
            return Err(CapabilityError::Malformed(
                "parent_token_id cannot equal token_id".into(),
            ));
        }
    }
    let dom = claims.issuer_domain.trim();
    if dom.is_empty()
        || dom.len() > MAX_IDENTITY_LEN
        || dom
            .chars()
            .any(|c| c.is_control() || c.is_ascii_whitespace())
    {
        return Err(CapabilityError::Malformed("invalid issuer_domain".into()));
    }
    let subj = claims.subject.trim();
    if subj.is_empty()
        || subj.len() > MAX_IDENTITY_LEN
        || subj
            .chars()
            .any(|c| c.is_control() || c.is_ascii_whitespace())
    {
        return Err(CapabilityError::Malformed("invalid subject".into()));
    }
    for t in &claims.allowed_tools {
        if t.trim().is_empty() || t != t.trim() || t.chars().any(char::is_control) {
            return Err(CapabilityError::Malformed(
                "invalid entry in allowed_tools".into(),
            ));
        }
    }
    for s in &claims.allowed_http_scopes {
        if s.trim().is_empty() || s != s.trim() || s.chars().any(char::is_control) {
            return Err(CapabilityError::Malformed(
                "invalid entry in allowed_http_scopes".into(),
            ));
        }
    }
    for root in &claims.allowed_download_roots {
        normalize_absolute_no_parent(root)?;
    }
    Ok(())
}

fn normalize_absolute_no_parent(path: &Path) -> Result<PathBuf, CapabilityError> {
    if !path.is_absolute() {
        return Err(CapabilityError::Malformed(format!(
            "download root '{}' must be an absolute path",
            path.display()
        )));
    }
    let mut normalized = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => normalized.push(p.as_os_str()),
            Component::RootDir => normalized.push(Component::RootDir.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                return Err(CapabilityError::Malformed(format!(
                    "download root '{}' must not contain '..'",
                    path.display()
                )));
            }
            Component::Normal(seg) => {
                if seg.to_string_lossy().contains('\0') {
                    return Err(CapabilityError::Malformed(
                        "download root contains NUL byte".into(),
                    ));
                }
                normalized.push(seg);
            }
        }
    }
    Ok(normalized)
}

fn cap_signing_bytes(
    claims: &ControlCapabilityClaims,
    attenuations: &[ControlAttenuation],
) -> Result<Vec<u8>, CapabilityError> {
    serde_json::to_vec(&(CONTROL_CAP_DOMAIN_TAG, claims, attenuations))
        .map_err(|e| CapabilityError::Malformed(format!("serialize capability signing tuple: {e}")))
}

/// Mint a new signed [`SignedControlCapability`] under `("monarr.bt.cap.v1", &claims, &attenuations)`.
pub fn mint_capability(
    issuer_key: &DaemonEd25519Key,
    claims: ControlCapabilityClaims,
) -> Result<SignedControlCapability, CapabilityError> {
    validate_claims(&claims)?;
    let attenuations = Vec::new();
    let msg = cap_signing_bytes(&claims, &attenuations)?;
    let signature_b64 = issuer_key.sign_b64(&msg);
    Ok(SignedControlCapability {
        claims,
        attenuations,
        signature_b64,
    })
}

/// Re-sign a [`SignedControlCapability`] with an additional monotone [`ControlAttenuation`] step.
///
/// Rejects widening of any dimension (tools, HTTP scopes, download roots, expiry) and
/// chains exceeding [`MAX_ATTENUATIONS`].
pub fn attenuate_capability(
    issuer_key: &DaemonEd25519Key,
    token: &SignedControlCapability,
    restriction: ControlAttenuation,
) -> Result<SignedControlCapability, CapabilityError> {
    if token.attenuations.len() >= MAX_ATTENUATIONS {
        return Err(CapabilityError::Malformed(
            "capability attenuation chain limit exceeded".into(),
        ));
    }
    verify_signature_with_pubkey(&issuer_key.public_key_bytes(), token)?;
    let current = token.effective_scope()?;

    if let Some(ref req_tools) = restriction.restrict_tools {
        for t in req_tools {
            if t.trim().is_empty() || t != t.trim() || t.chars().any(char::is_control) {
                return Err(CapabilityError::Malformed(
                    "invalid tool in restrict_tools".into(),
                ));
            }
        }
        let prev_has_wildcard = current.allowed_tools.iter().any(|t| t == "*");
        if !prev_has_wildcard {
            for t in req_tools {
                if t == "*" || !current.allowed_tools.iter().any(|prev| prev == t) {
                    return Err(CapabilityError::ScopeDenied(format!(
                        "cannot widen allowed_tools with '{t}'"
                    )));
                }
            }
        }
    }

    if let Some(ref req_scopes) = restriction.restrict_http_scopes {
        for s in req_scopes {
            if s.trim().is_empty() || s != s.trim() || s.chars().any(char::is_control) {
                return Err(CapabilityError::Malformed(
                    "invalid scope in restrict_http_scopes".into(),
                ));
            }
        }
        let prev_has_wildcard = current.allowed_http_scopes.iter().any(|s| s == "*");
        if !prev_has_wildcard {
            for s in req_scopes {
                if s == "*"
                    || !current
                        .allowed_http_scopes
                        .iter()
                        .any(|prev| prev.eq_ignore_ascii_case(s))
                {
                    return Err(CapabilityError::ScopeDenied(format!(
                        "cannot widen allowed_http_scopes with '{s}'"
                    )));
                }
            }
        }
    }

    if let Some(ref req_roots) = restriction.restrict_download_roots {
        if req_roots.is_empty() {
            return Err(CapabilityError::ScopeDenied(
                "restrict_download_roots must not be empty".into(),
            ));
        }
        if current.download_paths_denied {
            return Err(CapabilityError::ScopeDenied(
                "cannot widen denied download roots".into(),
            ));
        }
        let mut norm_req = Vec::with_capacity(req_roots.len());
        for r in req_roots {
            norm_req.push(normalize_absolute_no_parent(r)?);
        }
        if !current.allowed_download_roots.is_empty() {
            for r in &norm_req {
                let within_existing = current
                    .allowed_download_roots
                    .iter()
                    .any(|prev| r.starts_with(prev));
                if !within_existing {
                    return Err(CapabilityError::ScopeDenied(format!(
                        "cannot widen or replace download root '{}'",
                        r.display()
                    )));
                }
            }
        }
    }

    if let Some(new_exp) = restriction.expires_at {
        if new_exp > current.expires_at {
            return Err(CapabilityError::ScopeDenied(
                "cannot extend capability expires_at during attenuation".into(),
            ));
        }
    }

    let mut attenuated = token.clone();
    attenuated.attenuations.push(restriction);
    let msg = cap_signing_bytes(&attenuated.claims, &attenuated.attenuations)?;
    attenuated.signature_b64 = issuer_key.sign_b64(&msg);
    Ok(attenuated)
}

impl SignedControlCapability {
    /// Compute the strictly narrowed [`EffectiveControlScope`] across base claims and all
    /// attenuations in order.
    pub fn effective_scope(&self) -> Result<EffectiveControlScope, CapabilityError> {
        validate_claims(&self.claims)?;
        if self.attenuations.len() > MAX_ATTENUATIONS {
            return Err(CapabilityError::Malformed(
                "capability attenuation chain limit exceeded".into(),
            ));
        }

        let mut tools = self.claims.allowed_tools.clone();
        let mut http_scopes = self.claims.allowed_http_scopes.clone();
        let mut roots: Option<Vec<PathBuf>> = if self.claims.allowed_download_roots.is_empty() {
            None
        } else {
            let mut norm = Vec::with_capacity(self.claims.allowed_download_roots.len());
            for p in &self.claims.allowed_download_roots {
                norm.push(normalize_absolute_no_parent(p)?);
            }
            Some(norm)
        };
        let mut download_paths_denied = false;
        let mut allow_destructive = self.claims.allow_destructive;
        let mut require_remote_hitl = self.claims.require_remote_hitl;
        let mut expires_at = self.claims.expires_at;

        for att in &self.attenuations {
            if let Some(ref restrict) = att.restrict_tools {
                for t in restrict {
                    if t.trim().is_empty() || t != t.trim() || t.chars().any(char::is_control) {
                        return Err(CapabilityError::Malformed(
                            "invalid tool in attenuation".into(),
                        ));
                    }
                }
                if tools.iter().any(|t| t == "*") {
                    tools = restrict.clone();
                } else if !restrict.iter().any(|t| t == "*") {
                    tools.retain(|t| restrict.iter().any(|r| r == t));
                }
            }

            if let Some(ref restrict) = att.restrict_http_scopes {
                for s in restrict {
                    if s.trim().is_empty() || s != s.trim() || s.chars().any(char::is_control) {
                        return Err(CapabilityError::Malformed(
                            "invalid http scope in attenuation".into(),
                        ));
                    }
                }
                if http_scopes.iter().any(|s| s == "*") {
                    http_scopes = restrict.clone();
                } else if !restrict.iter().any(|s| s == "*") {
                    http_scopes.retain(|s| restrict.iter().any(|r| r.eq_ignore_ascii_case(s)));
                }
            }

            if let Some(ref restrict) = att.restrict_download_roots {
                if restrict.is_empty() {
                    download_paths_denied = true;
                    roots = Some(Vec::new());
                } else {
                    let mut norm_restrict = Vec::with_capacity(restrict.len());
                    for r in restrict {
                        norm_restrict.push(normalize_absolute_no_parent(r)?);
                    }
                    match &roots {
                        None => {
                            roots = Some(norm_restrict);
                        }
                        Some(prev) => {
                            let mut intersected = Vec::new();
                            for r in &norm_restrict {
                                if prev.iter().any(|p| r.starts_with(p)) && !intersected.contains(r)
                                {
                                    intersected.push(r.clone());
                                }
                            }
                            for p in prev {
                                if norm_restrict.iter().any(|r| p.starts_with(r))
                                    && !intersected.contains(p)
                                {
                                    intersected.push(p.clone());
                                }
                            }
                            if intersected.is_empty() {
                                download_paths_denied = true;
                            }
                            roots = Some(intersected);
                        }
                    }
                }
            }

            if att.deny_destructive {
                allow_destructive = false;
            }
            if att.force_remote_hitl {
                require_remote_hitl = true;
            }
            if let Some(att_exp) = att.expires_at {
                if att_exp < expires_at {
                    expires_at = att_exp;
                }
            }
        }

        Ok(EffectiveControlScope {
            allowed_tools: tools,
            allowed_http_scopes: http_scopes,
            allowed_download_roots: roots.unwrap_or_default(),
            allow_destructive,
            require_remote_hitl,
            expires_at,
            download_paths_denied,
        })
    }
}

/// Serialize and encode a [`SignedControlCapability`] into `cap1.<base64url>` (bounded to `16 KiB`).
pub fn encode_cap_token(token: &SignedControlCapability) -> Result<String, CapabilityError> {
    let json = serde_json::to_vec(token)
        .map_err(|e| CapabilityError::Malformed(format!("encode capability JSON: {e}")))?;
    let encoded = format!("{CAP_TOKEN_PREFIX}{}", B64URL.encode(&json));
    if encoded.len() > MAX_CAP_TOKEN_BYTES {
        return Err(CapabilityError::Malformed(format!(
            "encoded capability token exceeds {MAX_CAP_TOKEN_BYTES} byte limit"
        )));
    }
    Ok(encoded)
}

/// Decode a `cap1.<base64url>` capability token string (enforcing the `16 KiB` cap).
pub fn decode_cap_token(raw: &str) -> Result<SignedControlCapability, CapabilityError> {
    let trimmed = raw.trim();
    if trimmed.len() > MAX_CAP_TOKEN_BYTES {
        return Err(CapabilityError::Malformed(format!(
            "capability token exceeds {MAX_CAP_TOKEN_BYTES} byte limit"
        )));
    }
    if trimmed.chars().any(char::is_whitespace) {
        return Err(CapabilityError::Malformed(
            "capability token contains whitespace".into(),
        ));
    }
    let Some(b64) = trimmed.strip_prefix(CAP_TOKEN_PREFIX) else {
        return Err(CapabilityError::Malformed(
            "capability token missing 'cap1.' prefix".into(),
        ));
    };
    if b64.is_empty() {
        return Err(CapabilityError::Malformed(
            "capability token payload is empty".into(),
        ));
    }
    let json_bytes = B64URL
        .decode(b64.as_bytes())
        .map_err(|e| CapabilityError::Malformed(format!("invalid capability base64url: {e}")))?;
    let token: SignedControlCapability = serde_json::from_slice(&json_bytes)
        .map_err(|e| CapabilityError::Malformed(format!("invalid capability JSON: {e}")))?;
    if token.attenuations.len() > MAX_ATTENUATIONS {
        return Err(CapabilityError::Malformed(
            "capability attenuation chain limit exceeded".into(),
        ));
    }
    validate_claims(&token.claims)?;
    Ok(token)
}

fn verify_signature_with_pubkey(
    issuer_pubkey: &[u8; 32],
    token: &SignedControlCapability,
) -> Result<(), CapabilityError> {
    validate_claims(&token.claims)?;
    if token.attenuations.len() > MAX_ATTENUATIONS {
        return Err(CapabilityError::Malformed(
            "capability attenuation chain limit exceeded".into(),
        ));
    }
    let msg = cap_signing_bytes(&token.claims, &token.attenuations)?;
    verify_ed25519_bytes(issuer_pubkey, &msg, &token.signature_b64)
        .map_err(|e| CapabilityError::SignatureInvalid(e.to_string()))
}

/// Verify signature, effective scope intersection, expiry, and revocation status (including
/// parent lineage revocation) for a [`SignedControlCapability`].
pub fn verify_control_capability(
    issuer_pubkey: &[u8; 32],
    token: &SignedControlCapability,
    revocations: &dyn RevocationChecker,
) -> Result<EffectiveControlScope, CapabilityError> {
    verify_signature_with_pubkey(issuer_pubkey, token)?;
    let scope = token.effective_scope()?;
    if scope.download_paths_denied {
        return Err(CapabilityError::ScopeDenied(
            "attenuated download roots intersected to empty set".into(),
        ));
    }
    if scope.expires_at <= Utc::now() {
        return Err(CapabilityError::Expired(
            "control capability has expired".into(),
        ));
    }
    match revocations.is_token_revoked(&token.claims.token_id) {
        Ok(true) => {
            return Err(CapabilityError::Revoked(format!(
                "capability '{}' has been revoked",
                token.claims.token_id
            )));
        }
        Ok(false) => {}
        Err(err) => {
            return Err(CapabilityError::Revoked(format!(
                "capability revocation check failed: {err}"
            )));
        }
    }
    if let Some(ref parent_id) = token.claims.parent_token_id {
        match revocations.is_token_revoked(parent_id) {
            Ok(true) => {
                return Err(CapabilityError::ParentRevoked(format!(
                    "parent capability '{parent_id}' has been revoked"
                )));
            }
            Ok(false) => {}
            Err(err) => {
                return Err(CapabilityError::ParentRevoked(format!(
                    "parent capability revocation check failed: {err}"
                )));
            }
        }
    }
    Ok(scope)
}

/// Decode a `cap1.<base64url>` string and verify it with [`verify_control_capability`].
pub fn decode_and_verify_cap_token(
    issuer_pubkey: &[u8; 32],
    raw: &str,
    revocations: &dyn RevocationChecker,
) -> Result<(SignedControlCapability, EffectiveControlScope), CapabilityError> {
    let token = decode_cap_token(raw)?;
    let scope = verify_control_capability(issuer_pubkey, &token, revocations)?;
    Ok((token, scope))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;

    #[test]
    fn disjoint_download_roots_fail_closed_even_if_manually_signed() {
        let issuer = DaemonEd25519Key::generate().unwrap();
        let now = Utc::now();
        let claims = ControlCapabilityClaims {
            token_id: "tok-disjoint".into(),
            parent_token_id: None,
            issuer_domain: "monarr.local".into(),
            subject: "agent@muddle.example".into(),
            preset: Some(CapabilityPreset::Arr),
            allowed_tools: vec!["monarr_search".into()],
            allowed_http_scopes: vec!["arr".into()],
            allowed_download_roots: vec![PathBuf::from("/downloads/movies")],
            allow_destructive: false,
            require_remote_hitl: false,
            issued_at: now - Duration::minutes(1),
            expires_at: now + Duration::hours(1),
        };
        let attenuations = vec![ControlAttenuation {
            restrict_download_roots: Some(vec![PathBuf::from("/downloads/tv")]),
            ..Default::default()
        }];
        let msg = cap_signing_bytes(&claims, &attenuations).unwrap();
        let forged_chain = SignedControlCapability {
            claims,
            attenuations,
            signature_b64: issuer.sign_b64(&msg),
        };
        let scope = forged_chain.effective_scope().unwrap();
        assert!(!scope.permits_download_path(Path::new("/downloads/movies/a.mkv")));
        assert!(!scope.permits_download_path(Path::new("/downloads/tv/b.mkv")));
        let err = verify_control_capability(
            &issuer.public_key_bytes(),
            &forged_chain,
            &NoopRevocationChecker,
        )
        .unwrap_err();
        assert_eq!(err.code(), "capability_scope_denied");
    }
}
