use crate::error::{EdgeError, Result};
use http::{header, HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri};
use monarr_capmail::{
    decode_and_verify_cap_token, decode_ed25519_pubkey_b64, CapabilityError, RevocationChecker,
};
use monarr_core::secret::redact_text_secrets;
use monarr_core::{EdgeAuthMode, EdgeCapmailAuthConfig};
use ring::digest::{digest, SHA256};
use std::collections::HashSet;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

pub const HEADER_CAP_SUBJECT: &str = "x-monarr-cap-subject";
pub const HEADER_CAP_TOKEN_ID: &str = "x-monarr-cap-token-id";

const MAX_REVOCATION_FILE_BYTES: u64 = 1024 * 1024;
const MAX_ISSUED_AT_CLOCK_SKEW_SECS: i64 = 30;

type RevocationFingerprint = (Option<SystemTime>, u64, [u8; 32]);

/// Verified CAPMail `cap1.*` principal metadata extracted at the edge.
#[derive(Debug, Clone)]
pub struct VerifiedCapPrincipal {
    pub subject: String,
    pub token_id: String,
    pub issuer_domain: String,
}

/// Auth rejection returned by `CapmailEdgeAuthenticator`.
#[derive(Debug, Clone)]
pub struct EdgeAuthRejection {
    pub status: StatusCode,
    pub code: &'static str,
    pub message: String,
}

impl EdgeAuthRejection {
    fn unauthorized(code: &'static str, msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::UNAUTHORIZED,
            code,
            message: msg.into(),
        }
    }

    fn forbidden(code: &'static str, msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::FORBIDDEN,
            code,
            message: msg.into(),
        }
    }
}

fn read_revocation_file_checked(path: &Path) -> Result<(Vec<u8>, RevocationFingerprint)> {
    let sym_meta = std::fs::symlink_metadata(path).map_err(|e| {
        EdgeError::Auth(format!(
            "failed to stat CAPMail revocation file '{}': {e}",
            path.display()
        ))
    })?;
    if sym_meta.file_type().is_symlink() {
        return Err(EdgeError::Auth(format!(
            "CAPMail revocation file '{}' must not be a symlink",
            path.display()
        )));
    }
    if !sym_meta.file_type().is_file() {
        return Err(EdgeError::Auth(format!(
            "CAPMail revocation file '{}' must be a regular file",
            path.display()
        )));
    }
    if sym_meta.len() > MAX_REVOCATION_FILE_BYTES {
        return Err(EdgeError::Auth(format!(
            "CAPMail revocation file '{}' exceeds 1 MiB limit",
            path.display()
        )));
    }

    let file = std::fs::File::open(path).map_err(|e| {
        EdgeError::Auth(format!(
            "failed to open CAPMail revocation file '{}': {e}",
            path.display()
        ))
    })?;
    let mut bytes = Vec::with_capacity(sym_meta.len().min(MAX_REVOCATION_FILE_BYTES) as usize);
    file.take(MAX_REVOCATION_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| {
            EdgeError::Auth(format!(
                "failed to read CAPMail revocation file '{}': {e}",
                path.display()
            ))
        })?;
    if bytes.len() as u64 > MAX_REVOCATION_FILE_BYTES {
        return Err(EdgeError::Auth(format!(
            "CAPMail revocation file '{}' exceeds 1 MiB limit",
            path.display()
        )));
    }

    let mut hash = [0u8; 32];
    hash.copy_from_slice(digest(&SHA256, &bytes).as_ref());
    let fp = (sym_meta.modified().ok(), bytes.len() as u64, hash);
    Ok((bytes, fp))
}

/// Fail-closed hot-reloading revocation list loaded from a newline-delimited file.
pub struct HotReloadRevocationStore {
    configured: bool,
    healthy: AtomicBool,
    had_entries: AtomicBool,
    revoked: RwLock<HashSet<String>>,
}

impl HotReloadRevocationStore {
    pub fn empty() -> Arc<Self> {
        Arc::new(Self {
            configured: false,
            healthy: AtomicBool::new(true),
            had_entries: AtomicBool::new(false),
            revoked: RwLock::new(HashSet::new()),
        })
    }

    pub fn from_file(path: &Path) -> Arc<Self> {
        let store = Arc::new(Self {
            configured: true,
            healthy: AtomicBool::new(false),
            had_entries: AtomicBool::new(false),
            revoked: RwLock::new(HashSet::new()),
        });
        let _ = store.reload_from_file(path);
        store
    }

    fn from_file_with_fingerprint(path: &Path) -> (Arc<Self>, Option<RevocationFingerprint>) {
        let store = Arc::new(Self {
            configured: true,
            healthy: AtomicBool::new(false),
            had_entries: AtomicBool::new(false),
            revoked: RwLock::new(HashSet::new()),
        });
        let fp = match read_revocation_file_checked(path) {
            Ok((bytes, fp)) => {
                if store.apply_loaded_bytes(path, &bytes).is_ok() {
                    Some(fp)
                } else {
                    None
                }
            }
            Err(_) => {
                store.mark_unhealthy();
                None
            }
        };
        (store, fp)
    }

    pub fn is_healthy(&self) -> bool {
        !self.configured || self.healthy.load(Ordering::Acquire)
    }

    fn mark_unhealthy(&self) {
        self.healthy.store(false, Ordering::Release);
    }

    fn apply_loaded_bytes(&self, path: &Path, bytes: &[u8]) -> Result<usize> {
        let raw = std::str::from_utf8(bytes).map_err(|e| {
            self.mark_unhealthy();
            EdgeError::Auth(format!(
                "CAPMail revocation file '{}' is not valid UTF-8: {e}",
                path.display()
            ))
        })?;
        let ids: HashSet<String> = raw
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .map(ToOwned::to_owned)
            .collect();
        let has_explicit_empty = raw
            .lines()
            .any(|line| line.trim().eq_ignore_ascii_case("# empty"));

        // Fail closed if a previously populated revocation list becomes 0 bytes / empty
        // without an explicit `# empty` marker (protects against non-atomic truncation).
        if ids.is_empty() && self.had_entries.load(Ordering::Acquire) && !has_explicit_empty {
            self.mark_unhealthy();
            return Err(EdgeError::Auth(format!(
                "CAPMail revocation file '{}' became empty without '# empty' marker; failing closed",
                path.display()
            )));
        }

        let count = ids.len();
        let mut guard = self.revoked.write().unwrap_or_else(|e| e.into_inner());
        *guard = ids;
        self.had_entries.store(count > 0, Ordering::Release);
        self.healthy.store(true, Ordering::Release);
        Ok(count)
    }

    pub fn reload_from_file(&self, path: &Path) -> Result<usize> {
        match read_revocation_file_checked(path) {
            Ok((bytes, _fp)) => self.apply_loaded_bytes(path, &bytes),
            Err(e) => {
                self.mark_unhealthy();
                Err(e)
            }
        }
    }
}

impl RevocationChecker for HotReloadRevocationStore {
    fn is_token_revoked(&self, token_id: &str) -> std::result::Result<bool, String> {
        if self.configured && !self.healthy.load(Ordering::Acquire) {
            return Err("CAPMail revocation store unavailable (fail-closed)".to_string());
        }
        let guard = self
            .revoked
            .read()
            .map_err(|_| "CAPMail revocation store lock poisoned".to_string())?;
        Ok(guard.contains(token_id))
    }
}

/// Offline Ed25519 CAPMail `cap1.*` capability authenticator for `monarr-edge`.
pub struct CapmailEdgeAuthenticator {
    enabled: bool,
    trusted_pubkeys: Vec<[u8; 32]>,
    trusted_domains: Vec<String>,
    revocations: Arc<HotReloadRevocationStore>,
    forward_identity_headers: bool,
    strip_token_upstream: bool,
}

impl CapmailEdgeAuthenticator {
    pub fn new(cfg: &EdgeCapmailAuthConfig, cancel: CancellationToken) -> Result<Self> {
        let mut trusted_pubkeys = Vec::with_capacity(cfg.trusted_issuer_pubkeys.len());
        for raw_pk in &cfg.trusted_issuer_pubkeys {
            let pk = decode_ed25519_pubkey_b64(raw_pk.trim()).map_err(|e| {
                EdgeError::Config(format!(
                    "invalid [edge.capmail_auth].trusted_issuer_pubkeys entry: {e}"
                ))
            })?;
            trusted_pubkeys.push(pk);
        }

        let trusted_domains: Vec<String> = cfg
            .trusted_issuer_domains
            .iter()
            .map(|d| d.trim().to_ascii_lowercase())
            .filter(|d| !d.is_empty())
            .collect();

        let revocations = match &cfg.revocation_file {
            Some(path) => {
                let (store, initial_fp) =
                    HotReloadRevocationStore::from_file_with_fingerprint(path);
                if !store.is_healthy() {
                    warn!(
                        path = %path.display(),
                        "CAPMail revocation file could not be read at startup; cap1.* verification will fail closed until readable"
                    );
                }
                spawn_revocation_reloader(
                    path.clone(),
                    store.clone(),
                    initial_fp,
                    Duration::from_secs(cfg.revocation_reload_secs.max(1)),
                    cancel,
                );
                store
            }
            None => HotReloadRevocationStore::empty(),
        };

        Ok(Self {
            enabled: cfg.enabled,
            trusted_pubkeys,
            trusted_domains,
            revocations,
            forward_identity_headers: cfg.forward_identity_headers,
            strip_token_upstream: cfg.strip_token_upstream,
        })
    }

    pub fn revocation_healthy(&self) -> bool {
        self.revocations.is_healthy()
    }

    pub fn forward_identity_headers(&self) -> bool {
        self.forward_identity_headers
    }

    pub fn strip_token_upstream(&self) -> bool {
        self.strip_token_upstream
    }

    /// Strip client-supplied identity headers to prevent spoofing.
    pub fn strip_identity_headers(headers: &mut HeaderMap) {
        headers.remove(HEADER_CAP_SUBJECT);
        headers.remove(HEADER_CAP_TOKEN_ID);
    }

    /// Remove any `Authorization: Bearer cap1.*` or `X-Api-Key: cap1.*` header values
    /// (case-insensitively across all values) while preserving non-`cap1.` credentials.
    pub fn strip_cap1_credentials(headers: &mut HeaderMap) {
        let retained_auth: Vec<HeaderValue> = headers
            .get_all(header::AUTHORIZATION)
            .iter()
            .filter(|val| {
                val.to_str()
                    .ok()
                    .and_then(parse_bearer_token)
                    .is_none_or(|tok| !has_prefix_ci(tok, "cap1."))
            })
            .cloned()
            .collect();
        headers.remove(header::AUTHORIZATION);
        for val in retained_auth {
            headers.append(header::AUTHORIZATION, val);
        }

        let api_key_name = HeaderName::from_static("x-api-key");
        let retained_api_keys: Vec<HeaderValue> = headers
            .get_all(&api_key_name)
            .iter()
            .filter(|val| {
                val.to_str()
                    .ok()
                    .map(str::trim)
                    .is_none_or(|tok| !has_prefix_ci(tok, "cap1."))
            })
            .cloned()
            .collect();
        headers.remove(&api_key_name);
        for val in retained_api_keys {
            headers.append(api_key_name.clone(), val);
        }
    }

    /// Backwards-compatible alias for [`Self::strip_cap1_credentials`].
    pub fn strip_cap1_authorization(headers: &mut HeaderMap) {
        Self::strip_cap1_credentials(headers);
    }

    /// Inject verified identity headers when explicitly opted in, sanitizing non-ASCII bytes
    /// so valid UTF-8 subjects are never silently dropped.
    pub fn apply_identity_headers(
        &self,
        headers: &mut HeaderMap,
        principal: &VerifiedCapPrincipal,
    ) {
        if !self.forward_identity_headers {
            return;
        }
        let subject = sanitize_header_value(&principal.subject);
        if let Ok(val) = HeaderValue::from_str(&subject) {
            headers.insert(HeaderName::from_static(HEADER_CAP_SUBJECT), val);
        }
        let token_id = sanitize_header_value(&principal.token_id);
        if let Ok(val) = HeaderValue::from_str(&token_id) {
            headers.insert(HeaderName::from_static(HEADER_CAP_TOKEN_ID), val);
        }
    }

    /// Validate an incoming request against the resolved route's `EdgeAuthMode`.
    ///
    /// Cross-plane `scap1.*` and `svch1.*` tokens are **always** rejected with `401`,
    /// regardless of route mode, header placement, duplicate headers, query parameters,
    /// or whether `capmail_auth.enabled` is true.
    pub fn evaluate(
        &self,
        method: &Method,
        uri: &Uri,
        headers: &HeaderMap,
        mode: EdgeAuthMode,
        required_scope: Option<&str>,
    ) -> std::result::Result<Option<VerifiedCapPrincipal>, EdgeAuthRejection> {
        // Strict cross-plane separation across ALL auth headers and query parameters.
        if contains_cross_plane_token(uri, headers) {
            return Err(EdgeAuthRejection::unauthorized(
                "cross_plane_token_rejected",
                "token plane is not accepted on HTTP edge routes",
            ));
        }

        match mode {
            EdgeAuthMode::Public => Ok(None),
            EdgeAuthMode::Passthrough => {
                if !self.enabled {
                    return Ok(None);
                }
                let mut cap1_candidates = Vec::new();
                for val in headers.get_all(header::AUTHORIZATION) {
                    if let Ok(raw) = val.to_str() {
                        if let Some(tok) = parse_bearer_token(raw) {
                            if has_prefix_ci(tok, "cap1.") {
                                cap1_candidates.push(tok);
                            }
                        }
                    }
                }
                for val in headers.get_all("x-api-key") {
                    if let Ok(raw) = val.to_str() {
                        let trimmed = raw.trim();
                        if has_prefix_ci(trimmed, "cap1.") {
                            cap1_candidates.push(trimmed);
                        }
                    }
                }
                match cap1_candidates.as_slice() {
                    [] => Ok(None),
                    [tok] => {
                        let principal = self.verify_cap1(method, tok, required_scope)?;
                        Ok(Some(principal))
                    }
                    _ => Err(EdgeAuthRejection::unauthorized(
                        "capability_malformed",
                        "multiple capability tokens are not permitted",
                    )),
                }
            }
            EdgeAuthMode::RequireCap1 => {
                if !self.enabled || self.trusted_pubkeys.is_empty() {
                    return Err(EdgeAuthRejection::unauthorized(
                        "capmail_auth_not_configured",
                        "CAPMail edge authentication is not configured",
                    ));
                }
                let auth_vals: Vec<&HeaderValue> =
                    headers.get_all(header::AUTHORIZATION).iter().collect();
                if auth_vals.len() > 1 {
                    return Err(EdgeAuthRejection::unauthorized(
                        "capability_malformed",
                        "multiple Authorization headers are not permitted",
                    ));
                }
                let bearer = auth_vals
                    .first()
                    .and_then(|v| v.to_str().ok())
                    .and_then(parse_bearer_token)
                    .ok_or_else(|| {
                        EdgeAuthRejection::unauthorized(
                            "capability_missing",
                            "Authorization: Bearer cap1.<token> is required",
                        )
                    })?;
                if !bearer.starts_with("cap1.") {
                    return Err(EdgeAuthRejection::unauthorized(
                        "capability_malformed",
                        "expected cap1.<token> bearer credential",
                    ));
                }
                let principal = self.verify_cap1(method, bearer, required_scope)?;
                Ok(Some(principal))
            }
        }
    }

    fn verify_cap1(
        &self,
        method: &Method,
        raw_token: &str,
        required_scope: Option<&str>,
    ) -> std::result::Result<VerifiedCapPrincipal, EdgeAuthRejection> {
        if self.trusted_pubkeys.is_empty() {
            return Err(EdgeAuthRejection::unauthorized(
                "capmail_auth_not_configured",
                "no trusted issuer public keys configured",
            ));
        }

        let mut last_err: Option<CapabilityError> = None;
        for pk in &self.trusted_pubkeys {
            match decode_and_verify_cap_token(pk, raw_token, self.revocations.as_ref()) {
                Ok((signed, scope)) => {
                    let max_issued_at = chrono::Utc::now()
                        + chrono::Duration::seconds(MAX_ISSUED_AT_CLOCK_SKEW_SECS);
                    if signed.claims.issued_at > max_issued_at {
                        return Err(EdgeAuthRejection::unauthorized(
                            "capability_not_yet_valid",
                            "capability issued_at is in the future",
                        ));
                    }

                    if !self.trusted_domains.is_empty() {
                        let dom = signed.claims.issuer_domain.trim().to_ascii_lowercase();
                        if !self.trusted_domains.iter().any(|allowed| allowed == &dom) {
                            return Err(EdgeAuthRejection::forbidden(
                                "capability_issuer_denied",
                                "capability issuer domain is not trusted",
                            ));
                        }
                    }

                    if let Some(req_scope) = required_scope.map(str::trim).filter(|s| !s.is_empty())
                    {
                        if !scope.permits_http_scope(req_scope) {
                            return Err(EdgeAuthRejection::forbidden(
                                "capability_scope_denied",
                                format!("capability does not grant required scope '{req_scope}'"),
                            ));
                        }
                    }

                    let is_mutating = matches!(
                        *method,
                        Method::POST | Method::PUT | Method::PATCH | Method::DELETE
                    );
                    if is_mutating {
                        if *method == Method::DELETE && !scope.allow_destructive {
                            return Err(EdgeAuthRejection::forbidden(
                                "capability_destructive_denied",
                                "capability does not permit destructive HTTP DELETE requests",
                            ));
                        }
                        if scope.require_remote_hitl {
                            return Err(EdgeAuthRejection::forbidden(
                                "capability_hitl_required",
                                "capability requires interactive remote HITL approval for mutating requests",
                            ));
                        }
                    }

                    return Ok(VerifiedCapPrincipal {
                        subject: signed.claims.subject,
                        token_id: signed.claims.token_id,
                        issuer_domain: signed.claims.issuer_domain,
                    });
                }
                Err(err @ CapabilityError::SignatureInvalid(_)) => {
                    last_err = Some(err);
                }
                Err(err) => {
                    return Err(map_cap_error(err));
                }
            }
        }

        Err(map_cap_error(last_err.unwrap_or_else(|| {
            CapabilityError::SignatureInvalid("untrusted issuer key".to_string())
        })))
    }
}

fn map_cap_error(err: CapabilityError) -> EdgeAuthRejection {
    let code = err.code();
    let msg = redact_edge_log(&err.to_string());
    match err {
        CapabilityError::ScopeDenied(_) => EdgeAuthRejection::forbidden(code, msg),
        _ => EdgeAuthRejection::unauthorized(code, msg),
    }
}

fn has_prefix_ci(input: &str, prefix: &str) -> bool {
    input
        .get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
}

fn is_cross_plane_token(tok: &str) -> bool {
    let trimmed = tok.trim();
    has_prefix_ci(trimmed, "scap1.") || has_prefix_ci(trimmed, "svch1.")
}

fn parse_bearer_token(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    if trimmed.len() >= 7 && trimmed[..7].eq_ignore_ascii_case("bearer ") {
        let tok = trimmed[7..].trim();
        (!tok.is_empty()).then_some(tok)
    } else {
        None
    }
}

fn header_value_contains_cross_plane(raw: &str) -> bool {
    let trimmed = raw.trim();
    if is_cross_plane_token(trimmed) {
        return true;
    }
    if let Some(bearer) = parse_bearer_token(trimmed) {
        if is_cross_plane_token(bearer) {
            return true;
        }
    }
    // Inspect scheme parameters such as `MediaBrowser Client="...", Token="scap1.xyz"`
    // or raw `Token=scap1.xyz` lists.
    let param_str = match trimmed.split_once(|c: char| c.is_ascii_whitespace()) {
        Some((_scheme, rest)) => rest.trim(),
        None => trimmed,
    };
    for part in param_str.split(',') {
        let piece = part.trim();
        let unquoted = piece.trim_matches(['"', '\'']).trim();
        if is_cross_plane_token(unquoted) {
            return true;
        }
        if let Some((_k, v)) = piece.split_once('=') {
            let val = v.trim().trim_matches(['"', '\'']).trim();
            if is_cross_plane_token(val) {
                return true;
            }
        }
    }
    false
}

fn contains_cross_plane_token(uri: &Uri, headers: &HeaderMap) -> bool {
    const AUTH_HEADERS: &[&str] = &[
        "authorization",
        "x-api-key",
        "x-emby-token",
        "x-emby-authorization",
        "x-mediabrowser-token",
        "x-plex-token",
    ];
    for name in AUTH_HEADERS {
        for val in headers.get_all(*name) {
            if let Ok(raw) = val.to_str() {
                if header_value_contains_cross_plane(raw) {
                    return true;
                }
            }
        }
    }

    if let Some(query) = uri.query() {
        for (k, v) in url::form_urlencoded::parse(query.as_bytes()) {
            let key_lower = k.to_ascii_lowercase();
            if matches!(
                key_lower.as_str(),
                "token" | "apikey" | "api_key" | "x-plex-token" | "x-api-key" | "x-emby-token"
            ) && is_cross_plane_token(&v)
            {
                return true;
            }
        }
    }

    false
}

fn sanitize_header_value(raw: &str) -> String {
    const HEX_UPPER: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(raw.len());
    for &b in raw.as_bytes() {
        if (0x20..=0x7e).contains(&b) {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX_UPPER[(b >> 4) as usize] as char);
            out.push(HEX_UPPER[(b & 0x0f) as usize] as char);
        }
    }
    out
}

fn spawn_revocation_reloader(
    path: PathBuf,
    store: Arc<HotReloadRevocationStore>,
    initial_fp: Option<RevocationFingerprint>,
    interval: Duration,
    cancel: CancellationToken,
) {
    tokio::spawn(async move {
        let mut last_fp = initial_fp;
        let mut ticker = tokio::time::interval(interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        ticker.tick().await;
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = ticker.tick() => {
                    let path_cloned = path.clone();
                    let store_cloned = store.clone();
                    let prev_fp = last_fp;
                    let reload_res = tokio::task::spawn_blocking(move || {
                        match read_revocation_file_checked(&path_cloned) {
                            Ok((bytes, cur_fp)) => {
                                if prev_fp.as_ref() != Some(&cur_fp) || !store_cloned.is_healthy() {
                                    let count = store_cloned.apply_loaded_bytes(&path_cloned, &bytes)?;
                                    Ok(Some((count, cur_fp)))
                                } else {
                                    Ok(None)
                                }
                            }
                            Err(e) => {
                                store_cloned.mark_unhealthy();
                                Err(e)
                            }
                        }
                    })
                    .await;

                    match reload_res {
                        Ok(Ok(Some((count, new_fp)))) => {
                            last_fp = Some(new_fp);
                            info!(path = %path.display(), count, "reloaded CAPMail edge revocation list");
                        }
                        Ok(Ok(None)) => {}
                        Ok(Err(e)) => {
                            warn!(error = %e, "CAPMail revocation reload failed; failing closed");
                        }
                        Err(e) => {
                            store.mark_unhealthy();
                            warn!(error = %e, "CAPMail revocation reload task panicked; failing closed");
                        }
                    }
                }
            }
        }
    });
}

/// Validate CAPMail edge auth config (pubkeys + revocation file readability) without binding TCP.
pub fn validate_capmail_auth_config(cfg: &EdgeCapmailAuthConfig) -> Result<()> {
    for raw_pk in &cfg.trusted_issuer_pubkeys {
        decode_ed25519_pubkey_b64(raw_pk.trim()).map_err(|e| {
            EdgeError::Config(format!(
                "invalid [edge.capmail_auth].trusted_issuer_pubkeys entry: {e}"
            ))
        })?;
    }
    if let Some(ref rev_path) = cfg.revocation_file {
        let (bytes, _) =
            read_revocation_file_checked(rev_path).map_err(|e| EdgeError::Config(e.to_string()))?;
        std::str::from_utf8(&bytes).map_err(|e| {
            EdgeError::Config(format!(
                "CAPMail revocation file '{}' is not valid UTF-8: {e}",
                rev_path.display()
            ))
        })?;
    }
    Ok(())
}

fn is_cap_token_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'~' | b'+' | b'/' | b'=' | b'-')
}

fn redact_cap_tokens_linear(input: &str) -> String {
    const PREFIXES: &[&[u8]] = &[b"scap1.", b"svch1.", b"cap1."];
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    let mut copy_from = 0usize;

    while i < bytes.len() {
        let at_boundary = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
        if at_boundary {
            let rem = &bytes[i..];
            if let Some(prefix) = PREFIXES
                .iter()
                .find(|p| rem.len() > p.len() && rem[..p.len()].eq_ignore_ascii_case(p))
            {
                let payload_start = i + prefix.len();
                let mut end = payload_start;
                while end < bytes.len() && is_cap_token_char(bytes[end]) {
                    end += 1;
                }
                if end > payload_start {
                    out.push_str(&input[copy_from..i]);
                    out.push_str("[REDACTED_CAP_TOKEN]");
                    i = end;
                    copy_from = end;
                    continue;
                }
            }
        }
        i += 1;
    }

    if copy_from == 0 {
        return input.to_string();
    }
    out.push_str(&input[copy_from..]);
    out
}

/// Redact `cap1.*`, `scap1.*`, `svch1.*` capability/lease tokens and standard secrets from log text.
pub fn redact_edge_log(input: &str) -> String {
    // Run linear scanner before `redact_text_secrets` so dotted tokens like `scap1.a.secret`
    // are redacted in full before partial prefix redaction, and once after as defense-in-depth.
    let pre = redact_cap_tokens_linear(input);
    let base = redact_text_secrets(&pre);
    redact_cap_tokens_linear(&base)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use monarr_capmail::{
        encode_cap_token, mint_capability, ControlCapabilityClaims, DaemonEd25519Key,
    };

    #[allow(clippy::too_many_arguments)]
    fn make_token_opts(
        key: &DaemonEd25519Key,
        token_id: &str,
        issuer_domain: &str,
        subject: &str,
        scopes: Vec<&str>,
        allow_destructive: bool,
        require_remote_hitl: bool,
        issued_offset_secs: i64,
        expires_in_secs: i64,
    ) -> String {
        let now = Utc::now();
        let claims = ControlCapabilityClaims {
            token_id: token_id.to_string(),
            parent_token_id: None,
            issuer_domain: issuer_domain.to_string(),
            subject: subject.to_string(),
            preset: None,
            allowed_tools: vec!["*".to_string()],
            allowed_http_scopes: scopes.into_iter().map(ToOwned::to_owned).collect(),
            allowed_download_roots: Vec::new(),
            allow_destructive,
            require_remote_hitl,
            issued_at: now + chrono::Duration::seconds(issued_offset_secs),
            expires_at: now + chrono::Duration::seconds(expires_in_secs),
        };
        let signed = mint_capability(key, claims).unwrap();
        encode_cap_token(&signed).unwrap()
    }

    fn make_token(
        key: &DaemonEd25519Key,
        token_id: &str,
        issuer_domain: &str,
        scopes: Vec<&str>,
        expires_in_secs: i64,
    ) -> String {
        make_token_opts(
            key,
            token_id,
            issuer_domain,
            "agent-1",
            scopes,
            false,
            false,
            -5,
            expires_in_secs,
        )
    }

    #[test]
    fn rejects_cross_plane_tokens_across_all_headers_duplicates_and_query() {
        let auth = CapmailEdgeAuthenticator::new(
            &EdgeCapmailAuthConfig::default(),
            CancellationToken::new(),
        )
        .unwrap();
        let root_uri: Uri = "/api/v1/status".parse().unwrap();

        for tok in ["scap1.abc123", "SCAP1.ABC123", "svch1.xyz789", "SvCh1.xyz"] {
            // Bearer in Authorization
            let mut h = HeaderMap::new();
            h.insert(
                header::AUTHORIZATION,
                HeaderValue::from_str(&format!("Bearer {tok}")).unwrap(),
            );
            let err = auth
                .evaluate(&Method::GET, &root_uri, &h, EdgeAuthMode::Passthrough, None)
                .unwrap_err();
            assert_eq!(err.status, StatusCode::UNAUTHORIZED);
            assert_eq!(err.code, "cross_plane_token_rejected");

            // Second header bypass attempt: benign Authorization + cross-plane X-Api-Key
            let mut h_combo = HeaderMap::new();
            h_combo.insert(
                header::AUTHORIZATION,
                HeaderValue::from_static("Bearer benign"),
            );
            h_combo.insert("x-api-key", HeaderValue::from_str(tok).unwrap());
            let err_combo = auth
                .evaluate(
                    &Method::GET,
                    &root_uri,
                    &h_combo,
                    EdgeAuthMode::Public,
                    None,
                )
                .unwrap_err();
            assert_eq!(err_combo.code, "cross_plane_token_rejected");

            // Duplicate Authorization headers
            let mut h_dup = HeaderMap::new();
            h_dup.append(
                header::AUTHORIZATION,
                HeaderValue::from_static("Bearer benign"),
            );
            h_dup.append(
                header::AUTHORIZATION,
                HeaderValue::from_str(&format!("Bearer {tok}")).unwrap(),
            );
            let err_dup = auth
                .evaluate(
                    &Method::GET,
                    &root_uri,
                    &h_dup,
                    EdgeAuthMode::Passthrough,
                    None,
                )
                .unwrap_err();
            assert_eq!(err_dup.code, "cross_plane_token_rejected");

            // MediaBrowser Authorization Token=...
            let mut h_mb = HeaderMap::new();
            h_mb.insert(
                header::AUTHORIZATION,
                HeaderValue::from_str(&format!(
                    "MediaBrowser Client=\"Web\", Device=\"Chrome\", Token=\"{tok}\""
                ))
                .unwrap(),
            );
            let err_mb = auth
                .evaluate(
                    &Method::GET,
                    &root_uri,
                    &h_mb,
                    EdgeAuthMode::Passthrough,
                    None,
                )
                .unwrap_err();
            assert_eq!(err_mb.code, "cross_plane_token_rejected");

            // Jellyfin / Emby / Plex headers
            for hdr_name in ["x-emby-token", "x-mediabrowser-token", "x-plex-token"] {
                let mut h_alt = HeaderMap::new();
                h_alt.insert(
                    HeaderName::from_static(hdr_name),
                    HeaderValue::from_str(tok).unwrap(),
                );
                let err_alt = auth
                    .evaluate(&Method::GET, &root_uri, &h_alt, EdgeAuthMode::Public, None)
                    .unwrap_err();
                assert_eq!(err_alt.code, "cross_plane_token_rejected");
            }

            // Query parameters
            for param in ["token", "apikey", "api_key", "x-plex-token"] {
                let uri: Uri = format!("/media/stream?{param}={tok}").parse().unwrap();
                let err_q = auth
                    .evaluate(
                        &Method::GET,
                        &uri,
                        &HeaderMap::new(),
                        EdgeAuthMode::Public,
                        None,
                    )
                    .unwrap_err();
                assert_eq!(err_q.code, "cross_plane_token_rejected");
            }
        }
    }

    #[tokio::test]
    async fn verifies_cap1_scope_expiry_issued_at_destructive_hitl_and_revocation_fail_closed() {
        let issuer = DaemonEd25519Key::generate().unwrap();
        let rev_file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(rev_file.path(), "# revoked\ntok-revoked\n").unwrap();

        let cfg = EdgeCapmailAuthConfig {
            enabled: true,
            trusted_issuer_pubkeys: vec![issuer.public_key_b64()],
            trusted_issuer_domains: vec!["monarr.local".into()],
            revocation_file: Some(rev_file.path().to_path_buf()),
            revocation_reload_secs: 60,
            forward_identity_headers: true,
            strip_token_upstream: true,
            default_mode: EdgeAuthMode::Passthrough,
            route_rules: Vec::new(),
        };
        let auth = CapmailEdgeAuthenticator::new(&cfg, CancellationToken::new()).unwrap();
        assert!(auth.strip_token_upstream());
        let uri: Uri = "/mcp".parse().unwrap();

        let ok_tok = make_token(&issuer, "tok-ok", "monarr.local", vec!["edge:mcp"], 300);
        let mut h_ok = HeaderMap::new();
        h_ok.insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {ok_tok}")).unwrap(),
        );
        let p = auth
            .evaluate(
                &Method::GET,
                &uri,
                &h_ok,
                EdgeAuthMode::RequireCap1,
                Some("edge:mcp"),
            )
            .unwrap()
            .unwrap();
        assert_eq!(p.subject, "agent-1");
        assert_eq!(p.token_id, "tok-ok");

        // strip_cap1_authorization removes cap1.* Bearer but preserves non-cap1 Authorization
        let mut h_strip = h_ok.clone();
        h_strip.append(
            header::AUTHORIZATION,
            HeaderValue::from_static("Basic dXNlcjpwYXNz"),
        );
        CapmailEdgeAuthenticator::strip_cap1_authorization(&mut h_strip);
        let remaining: Vec<&str> = h_strip
            .get_all(header::AUTHORIZATION)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .collect();
        assert_eq!(remaining, vec!["Basic dXNlcjpwYXNz"]);

        // Non-ASCII subject is sanitized rather than dropped
        let mut h_id = HeaderMap::new();
        auth.apply_identity_headers(
            &mut h_id,
            &VerifiedCapPrincipal {
                subject: "agent-ü".into(),
                token_id: "tok-1".into(),
                issuer_domain: "monarr.local".into(),
            },
        );
        assert_eq!(
            h_id.get(HEADER_CAP_SUBJECT).unwrap().to_str().unwrap(),
            "agent-%C3%BC"
        );

        // allow_destructive = false rejects DELETE with 403 capability_destructive_denied
        let err_del = auth
            .evaluate(
                &Method::DELETE,
                &uri,
                &h_ok,
                EdgeAuthMode::RequireCap1,
                Some("edge:mcp"),
            )
            .unwrap_err();
        assert_eq!(err_del.status, StatusCode::FORBIDDEN);
        assert_eq!(err_del.code, "capability_destructive_denied");

        // allow_destructive = true permits DELETE
        let dest_tok = make_token_opts(
            &issuer,
            "tok-dest",
            "monarr.local",
            "agent-1",
            vec!["edge:mcp"],
            true,
            false,
            -5,
            300,
        );
        let mut h_dest = HeaderMap::new();
        h_dest.insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {dest_tok}")).unwrap(),
        );
        assert!(auth
            .evaluate(
                &Method::DELETE,
                &uri,
                &h_dest,
                EdgeAuthMode::RequireCap1,
                Some("edge:mcp"),
            )
            .is_ok());

        // require_remote_hitl = true denies mutating requests but permits GET
        let hitl_tok = make_token_opts(
            &issuer,
            "tok-hitl",
            "monarr.local",
            "agent-1",
            vec!["edge:mcp"],
            true,
            true,
            -5,
            300,
        );
        let mut h_hitl = HeaderMap::new();
        h_hitl.insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {hitl_tok}")).unwrap(),
        );
        assert!(auth
            .evaluate(
                &Method::GET,
                &uri,
                &h_hitl,
                EdgeAuthMode::RequireCap1,
                Some("edge:mcp"),
            )
            .is_ok());
        for method in [Method::POST, Method::PUT, Method::PATCH, Method::DELETE] {
            let err_hitl = auth
                .evaluate(
                    &method,
                    &uri,
                    &h_hitl,
                    EdgeAuthMode::RequireCap1,
                    Some("edge:mcp"),
                )
                .unwrap_err();
            assert_eq!(err_hitl.status, StatusCode::FORBIDDEN);
            assert_eq!(err_hitl.code, "capability_hitl_required");
        }

        // Future-dated issued_at (> 30s) -> 401 capability_not_yet_valid
        let fut_tok = make_token_opts(
            &issuer,
            "tok-future",
            "monarr.local",
            "agent-1",
            vec!["edge:mcp"],
            false,
            false,
            120,
            600,
        );
        let mut h_fut = HeaderMap::new();
        h_fut.insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {fut_tok}")).unwrap(),
        );
        let err_fut = auth
            .evaluate(
                &Method::GET,
                &uri,
                &h_fut,
                EdgeAuthMode::RequireCap1,
                Some("edge:mcp"),
            )
            .unwrap_err();
        assert_eq!(err_fut.status, StatusCode::UNAUTHORIZED);
        assert_eq!(err_fut.code, "capability_not_yet_valid");

        // Missing required scope -> 403
        let err_scope = auth
            .evaluate(
                &Method::GET,
                &uri,
                &h_ok,
                EdgeAuthMode::RequireCap1,
                Some("edge:upstream:qbit"),
            )
            .unwrap_err();
        assert_eq!(err_scope.status, StatusCode::FORBIDDEN);

        // Revoked -> 401
        let rev_tok = make_token(
            &issuer,
            "tok-revoked",
            "monarr.local",
            vec!["edge:mcp"],
            300,
        );
        let mut h_rev = HeaderMap::new();
        h_rev.insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {rev_tok}")).unwrap(),
        );
        let err_rev = auth
            .evaluate(
                &Method::GET,
                &uri,
                &h_rev,
                EdgeAuthMode::RequireCap1,
                Some("edge:mcp"),
            )
            .unwrap_err();
        assert_eq!(err_rev.status, StatusCode::UNAUTHORIZED);
        assert_eq!(err_rev.code, "capability_revoked");

        // Expired -> 401
        let exp_tok = make_token(&issuer, "tok-exp", "monarr.local", vec!["edge:mcp"], -10);
        let mut h_exp = HeaderMap::new();
        h_exp.insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {exp_tok}")).unwrap(),
        );
        let err_exp = auth
            .evaluate(
                &Method::GET,
                &uri,
                &h_exp,
                EdgeAuthMode::RequireCap1,
                Some("edge:mcp"),
            )
            .unwrap_err();
        assert_eq!(err_exp.status, StatusCode::UNAUTHORIZED);
        assert_eq!(err_exp.code, "capability_expired");

        // Unreadable revocation file -> fail-closed 401
        let bad_cfg = EdgeCapmailAuthConfig {
            revocation_file: Some(PathBuf::from("/nonexistent/monarr-edge-revoked.txt")),
            ..cfg
        };
        let bad_auth = CapmailEdgeAuthenticator::new(&bad_cfg, CancellationToken::new()).unwrap();
        let err_fc = bad_auth
            .evaluate(
                &Method::GET,
                &uri,
                &h_ok,
                EdgeAuthMode::RequireCap1,
                Some("edge:mcp"),
            )
            .unwrap_err();
        assert_eq!(err_fc.status, StatusCode::UNAUTHORIZED);
    }

    #[test]
    fn revocation_store_fails_closed_on_truncation_symlink_and_oversized_file() {
        let dir = tempfile::tempdir().unwrap();
        let rev_path = dir.path().join("revoked.txt");
        std::fs::write(&rev_path, "tok-1\n").unwrap();

        let store = HotReloadRevocationStore::from_file(&rev_path);
        assert!(store.is_healthy());
        assert!(store.is_token_revoked("tok-1").unwrap());

        // Truncate to 0 bytes without `# empty` -> fail closed!
        std::fs::write(&rev_path, "").unwrap();
        assert!(store.reload_from_file(&rev_path).is_err());
        assert!(!store.is_healthy());
        assert!(store.is_token_revoked("tok-1").is_err());

        // Explicit `# empty` marker restores health with 0 revocations
        std::fs::write(&rev_path, "# empty\n").unwrap();
        assert_eq!(store.reload_from_file(&rev_path).unwrap(), 0);
        assert!(store.is_healthy());
        assert!(!store.is_token_revoked("tok-1").unwrap());

        // > 1 MiB file rejected
        let big_path = dir.path().join("big.txt");
        std::fs::write(
            &big_path,
            vec![b'a'; (MAX_REVOCATION_FILE_BYTES as usize) + 1],
        )
        .unwrap();
        assert!(store.reload_from_file(&big_path).is_err());
        assert!(!store.is_healthy());

        // Symlink rejected
        #[cfg(unix)]
        {
            let link_path = dir.path().join("revoked-link.txt");
            std::os::unix::fs::symlink(&rev_path, &link_path).unwrap();
            assert!(store.reload_from_file(&link_path).is_err());
            assert!(!store.is_healthy());
        }
    }

    #[test]
    fn strip_cap1_credentials_removes_bearer_and_x_api_key_while_preserving_other_values() {
        let mut headers = HeaderMap::new();
        headers.append(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer cap1.secret-token-1"),
        );
        headers.append(
            header::AUTHORIZATION,
            HeaderValue::from_static("bearer CAP1.secret-token-2"),
        );
        headers.append(
            header::AUTHORIZATION,
            HeaderValue::from_static("Basic dXNlcjpwYXNz"),
        );
        headers.append(
            HeaderName::from_static("x-api-key"),
            HeaderValue::from_static("cap1.api-key-token"),
        );
        headers.append(
            HeaderName::from_static("x-api-key"),
            HeaderValue::from_static("  CAP1.upper-key-token  "),
        );
        headers.append(
            HeaderName::from_static("x-api-key"),
            HeaderValue::from_static("qbit-key"),
        );

        CapmailEdgeAuthenticator::strip_cap1_credentials(&mut headers);

        let remaining_auth: Vec<&str> = headers
            .get_all(header::AUTHORIZATION)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .collect();
        assert_eq!(remaining_auth, vec!["Basic dXNlcjpwYXNz"]);

        let remaining_keys: Vec<&str> = headers
            .get_all("x-api-key")
            .iter()
            .filter_map(|v| v.to_str().ok())
            .collect();
        assert_eq!(remaining_keys, vec!["qbit-key"]);

        // Ensure stripping when only cap1.* X-Api-Key exists leaves the header completely absent.
        let mut only_cap1 = HeaderMap::new();
        only_cap1.insert(
            HeaderName::from_static("x-api-key"),
            HeaderValue::from_static("cap1.only-token"),
        );
        CapmailEdgeAuthenticator::strip_cap1_credentials(&mut only_cap1);
        assert!(!only_cap1.contains_key("x-api-key"));
    }

    #[test]
    fn redacts_tokens_in_logs_across_delimiters_and_cases() {
        let out = redact_edge_log("Authorization Bearer cap1.secretpayload123 failed");
        assert!(!out.contains("secretpayload123"));
        assert!(out.contains("[REDACTED_CAP_TOKEN]"));

        let json = redact_edge_log(r#"{"t":"cap1.a.b+c/d=e","l":"SCAP1.head.tail_99"}"#);
        assert!(!json.contains("a.b"));
        assert!(!json.contains("tail_99"));
        assert_eq!(
            json,
            r#"{"t":"[REDACTED_CAP_TOKEN]","l":"[REDACTED_CAP_TOKEN]"}"#
        );

        let query = redact_edge_log("GET /x?token=svch1.foo.bar&ok=1 (CAP1.seg1.seg2)");
        assert!(!query.contains("foo.bar"));
        assert!(!query.contains("seg1.seg2"));
        assert!(query.contains("[REDACTED_CAP_TOKEN]"));
    }
}
