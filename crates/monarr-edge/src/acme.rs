use crate::error::{EdgeError, Result};
use crate::tls::{build_tls_acceptor_with_resolver, HotReloadCertResolver};
use bytes::Bytes;
use chrono::Utc;
use hyper_rustls::HttpsConnectorBuilder;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::client::legacy::Client as HyperClient;
use hyper_util::rt::TokioExecutor;
use instant_acme::{
    Account, AccountCredentials, AuthorizationStatus, BodyWrapper, ChallengeType, HttpClient,
    Identifier, LetsEncrypt, NewAccount, NewOrder, OrderStatus, RetryPolicy,
};
use monarr_core::{EdgeAcmeConfig, EdgeTlsConfig};
use rcgen::{CertificateParams, DistinguishedName, KeyPair, PKCS_ECDSA_P256_SHA256};
#[allow(deprecated)] // rustls 0.23 ring provider constructor
use rustls::crypto::ring::default_provider;
use rustls::crypto::ring::sign::any_supported_type;
use rustls::sign::CertifiedKey;
use rustls::{ClientConfig, RootCertStore};
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio_rustls::TlsAcceptor;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use uuid::Uuid;
use x509_parser::extensions::GeneralName;

const RENEWAL_CHECK_INTERVAL: Duration = Duration::from_secs(6 * 3600);
const SECS_PER_DAY: i64 = 86_400;

/// Thread-safe in-memory store for active ACME HTTP-01 challenge responses.
#[derive(Debug, Default)]
pub struct AcmeChallengeStore {
    tokens: RwLock<HashMap<String, String>>,
}

impl AcmeChallengeStore {
    /// Create a new shared HTTP-01 challenge store.
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Register a challenge `token` -> `key_auth` mapping.
    pub fn insert(&self, token: String, key_auth: String) {
        let mut guard = self.tokens.write().unwrap_or_else(|e| e.into_inner());
        guard.insert(token, key_auth);
    }

    /// Remove a challenge `token` after validation finishes or aborts.
    pub fn remove(&self, token: &str) {
        let mut guard = self.tokens.write().unwrap_or_else(|e| e.into_inner());
        guard.remove(token);
    }

    /// Look up the key authorization for `token`, if currently active.
    pub fn get(&self, token: &str) -> Option<String> {
        let guard = self.tokens.read().unwrap_or_else(|e| e.into_inner());
        guard.get(token).cloned()
    }
}

/// Resolve the effective ACME directory URL accounting for `staging = true`.
pub fn effective_directory_url(cfg: &EdgeAcmeConfig) -> String {
    let trimmed = cfg.directory_url.trim();
    if cfg.staging && (trimmed.is_empty() || trimmed == LetsEncrypt::Production.url()) {
        LetsEncrypt::Staging.url().to_string()
    } else {
        trimmed.to_string()
    }
}

/// Validate `[edge.tls.acme]` configuration and verify `cache_dir` is writable/creatable
/// without creating any files or directories during `--check`.
pub fn validate_acme_config(cfg: &EdgeAcmeConfig) -> Result<()> {
    if !cfg.enabled {
        return Ok(());
    }
    if !cfg.agree_tos {
        return Err(EdgeError::Config(
            "[edge.tls.acme].agree_tos must be true when ACME is enabled".into(),
        ));
    }
    if cfg.domains.is_empty() {
        return Err(EdgeError::Config(
            "[edge.tls.acme].domains must be non-empty when ACME is enabled".into(),
        ));
    }
    if cfg.cache_dir.as_os_str().is_empty() {
        return Err(EdgeError::Config(
            "[edge.tls.acme].cache_dir must not be empty when ACME is enabled".into(),
        ));
    }

    check_dir_writable_or_creatable(&cfg.cache_dir)?;
    Ok(())
}

fn check_dir_writable_or_creatable(dir: &Path) -> Result<()> {
    if dir.exists() {
        let meta = fs::metadata(dir).map_err(|e| {
            EdgeError::Config(format!(
                "cannot stat [edge.tls.acme].cache_dir '{}': {e}",
                dir.display()
            ))
        })?;
        if !meta.is_dir() {
            return Err(EdgeError::Config(format!(
                "[edge.tls.acme].cache_dir '{}' exists but is not a directory",
                dir.display()
            )));
        }
        if meta.permissions().readonly() {
            return Err(EdgeError::Config(format!(
                "[edge.tls.acme].cache_dir '{}' is read-only",
                dir.display()
            )));
        }
        return Ok(());
    }

    let abs = if dir.is_absolute() {
        dir.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|e| {
                EdgeError::Config(format!(
                    "cannot resolve working directory for [edge.tls.acme].cache_dir '{}': {e}",
                    dir.display()
                ))
            })?
            .join(dir)
    };

    for ancestor in abs.ancestors().skip(1) {
        if ancestor.exists() {
            let meta = fs::metadata(ancestor).map_err(|e| {
                EdgeError::Config(format!(
                    "cannot stat parent '{}' of [edge.tls.acme].cache_dir '{}': {e}",
                    ancestor.display(),
                    dir.display()
                ))
            })?;
            if !meta.is_dir() {
                return Err(EdgeError::Config(format!(
                    "parent '{}' of [edge.tls.acme].cache_dir '{}' is not a directory",
                    ancestor.display(),
                    dir.display()
                )));
            }
            if meta.permissions().readonly() {
                return Err(EdgeError::Config(format!(
                    "parent '{}' of [edge.tls.acme].cache_dir '{}' is read-only",
                    ancestor.display(),
                    dir.display()
                )));
            }
            return Ok(());
        }
    }

    Err(EdgeError::Config(format!(
        "[edge.tls.acme].cache_dir '{}' has no existing writable parent directory",
        dir.display()
    )))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedCertStatus {
    pub valid_now: bool,
    pub covers_domains: bool,
    pub needs_renewal: bool,
    pub remaining_days: i64,
}

/// Inspect a cached `cert.pem`/`key.pem` pair for cryptographic match, validity window,
/// SAN domain coverage, and renewal threshold.
pub fn inspect_cached_certificate(
    cert_path: &Path,
    key_path: &Path,
    required_domains: &[String],
    renew_before_days: u32,
    now_unix: i64,
) -> Result<CachedCertStatus> {
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_file_iter(cert_path)
        .map_err(|e| {
            EdgeError::Tls(format!(
                "failed to open cached ACME cert '{}': {e}",
                cert_path.display()
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|e| {
            EdgeError::Tls(format!(
                "failed to parse cached ACME cert '{}': {e}",
                cert_path.display()
            ))
        })?;
    if certs.is_empty() {
        return Err(EdgeError::Tls(format!(
            "cached ACME cert '{}' contains no certificates",
            cert_path.display()
        )));
    }

    let key = PrivateKeyDer::from_pem_file(key_path).map_err(|e| {
        EdgeError::Tls(format!(
            "failed to read cached ACME key '{}': {e}",
            key_path.display()
        ))
    })?;
    let signing_key = any_supported_type(&key).map_err(|e| {
        EdgeError::Tls(format!(
            "unsupported cached ACME private key '{}': {e}",
            key_path.display()
        ))
    })?;

    let certified = CertifiedKey::new(certs, signing_key);
    certified.keys_match().map_err(|e| {
        EdgeError::Tls(format!(
            "cached ACME cert '{}' does not match key '{}': {e}",
            cert_path.display(),
            key_path.display()
        ))
    })?;

    let (_, leaf) = x509_parser::parse_x509_certificate(certified.cert[0].as_ref()).map_err(|e| {
        EdgeError::Tls(format!(
            "failed to parse X.509 leaf certificate '{}': {e}",
            cert_path.display()
        ))
    })?;

    let not_before = leaf.validity().not_before.timestamp();
    let not_after = leaf.validity().not_after.timestamp();
    let valid_now = now_unix >= not_before && now_unix < not_after;
    let remaining_secs = not_after.saturating_sub(now_unix);
    let remaining_days = remaining_secs / SECS_PER_DAY;

    let mut dns_sans = HashSet::new();
    if let Ok(Some(san_ext)) = leaf.subject_alternative_name() {
        for name in &san_ext.value.general_names {
            if let GeneralName::DNSName(dns) = name {
                dns_sans.insert(dns.to_ascii_lowercase());
            }
        }
    }
    let covers_domains = required_domains
        .iter()
        .all(|d| dns_sans.contains(&d.to_ascii_lowercase()));

    let renew_threshold_secs = i64::from(renew_before_days).saturating_mul(SECS_PER_DAY);
    let needs_renewal = !valid_now || !covers_domains || remaining_secs <= renew_threshold_secs;

    Ok(CachedCertStatus {
        valid_now,
        covers_domains,
        needs_renewal,
        remaining_days,
    })
}

fn ensure_cache_dir(dir: &Path) -> Result<()> {
    fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Atomically write a file inside `cache_dir` using a unique temp file + rename.
/// Secret files (`account.json`, `key.pem`) are created with mode `0600` on Unix.
pub(crate) fn write_file_atomic(path: &Path, contents: &[u8], secret: bool) -> Result<()> {
    let parent = path.parent().ok_or_else(|| {
        EdgeError::Config(format!("invalid ACME cache path '{}'", path.display()))
    })?;
    ensure_cache_dir(parent)?;

    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("acme-file");
    let tmp_path = parent.join(format!(".{file_name}.tmp.{}", Uuid::new_v4()));

    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(if secret { 0o600 } else { 0o644 });
    }

    let write_res = (|| -> std::io::Result<()> {
        let mut file = opts.open(&tmp_path)?;
        file.write_all(contents)?;
        file.sync_all()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = if secret { 0o600 } else { 0o644 };
            file.set_permissions(fs::Permissions::from_mode(mode))?;
        }
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(EdgeError::Io(err));
    }

    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(EdgeError::Io(err));
    }
    Ok(())
}

#[derive(Serialize, Deserialize)]
struct StoredAcmeAccount {
    directory_url: String,
    credentials: AccountCredentials,
}

struct ChallengeCleanupGuard {
    store: Arc<AcmeChallengeStore>,
    tokens: Vec<String>,
}

impl ChallengeCleanupGuard {
    fn new(store: Arc<AcmeChallengeStore>) -> Self {
        Self {
            store,
            tokens: Vec::new(),
        }
    }

    fn track(&mut self, token: String) {
        self.tokens.push(token);
    }
}

impl Drop for ChallengeCleanupGuard {
    fn drop(&mut self) {
        for token in &self.tokens {
            self.store.remove(token);
        }
    }
}

fn build_acme_http_client() -> Result<Box<dyn HttpClient>> {
    #[allow(deprecated)] // rustls 0.23 ring provider constructor
    let provider = Arc::new(default_provider());
    let mut roots = RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let tls_cfg = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| EdgeError::Tls(format!("ACME HTTP client TLS setup failed: {e}")))?
        .with_root_certificates(roots)
        .with_no_client_auth();

    let mut http = HttpConnector::new();
    http.enforce_http(false);
    http.set_connect_timeout(Some(Duration::from_secs(15)));

    let connector = HttpsConnectorBuilder::new()
        .with_tls_config(tls_cfg)
        .https_or_http()
        .enable_all_versions()
        .wrap_connector(http);

    let client: HyperClient<_, BodyWrapper<Bytes>> =
        HyperClient::builder(TokioExecutor::new()).build(connector);
    Ok(Box::new(client))
}

/// Pure-Rust ACME v2 (RFC 8555) certificate provisioning and renewal manager.
pub struct AcmeManager {
    cfg: EdgeAcmeConfig,
    challenges: Arc<AcmeChallengeStore>,
}

impl AcmeManager {
    /// Construct a new `AcmeManager` sharing `challenges` with the HTTP-01 listener.
    pub fn new(cfg: EdgeAcmeConfig, challenges: Arc<AcmeChallengeStore>) -> Self {
        Self { cfg, challenges }
    }

    /// Path to cached PEM certificate chain (`cert.pem`).
    pub fn cert_path(&self) -> PathBuf {
        self.cfg.cache_dir.join("cert.pem")
    }

    /// Path to cached PEM private key (`key.pem`, mode `0600`).
    pub fn key_path(&self) -> PathBuf {
        self.cfg.cache_dir.join("key.pem")
    }

    /// Path to persisted ACME account credentials (`account.json`, mode `0600`).
    pub fn account_path(&self) -> PathBuf {
        self.cfg.cache_dir.join("account.json")
    }

    /// Inspect the cached certificate pair on disk, if both files exist and are valid PEM.
    pub fn inspect_cached_cert(&self) -> Option<CachedCertStatus> {
        let cert_path = self.cert_path();
        let key_path = self.key_path();
        if !cert_path.exists() || !key_path.exists() {
            return None;
        }
        match inspect_cached_certificate(
            &cert_path,
            &key_path,
            &self.cfg.domains,
            self.cfg.renew_before_days,
            Utc::now().timestamp(),
        ) {
            Ok(status) => Some(status),
            Err(e) => {
                warn!(error = %e, "cached ACME certificate failed validation; will re-provision");
                None
            }
        }
    }

    /// Returns `true` when no valid cached cert exists or remaining lifetime is within `renew_before_days`.
    pub fn cached_cert_needs_renewal(&self) -> bool {
        match self.inspect_cached_cert() {
            Some(status) => status.needs_renewal,
            None => true,
        }
    }

    async fn load_or_create_account(&self) -> Result<Account> {
        let directory_url = effective_directory_url(&self.cfg);
        let account_path = self.account_path();

        if account_path.exists() {
            match fs::read(&account_path) {
                Ok(raw) => {
                    let stored_creds =
                        if let Ok(stored) = serde_json::from_slice::<StoredAcmeAccount>(&raw) {
                            if stored.directory_url == directory_url {
                                Some(stored.credentials)
                            } else {
                                info!(
                                    old_dir = %stored.directory_url,
                                    new_dir = %directory_url,
                                    "ACME directory URL changed; registering fresh ACME account"
                                );
                                None
                            }
                        } else {
                            serde_json::from_slice::<AccountCredentials>(&raw).ok()
                        };

                    if let Some(credentials) = stored_creds {
                        let http = build_acme_http_client()?;
                        match Account::builder_with_http(http)
                            .from_credentials(credentials)
                            .await
                        {
                            Ok(account) => return Ok(account),
                            Err(e) => {
                                warn!(
                                    error = %e,
                                    "failed to restore cached ACME account; registering a new account"
                                );
                            }
                        }
                    }
                }
                Err(e) => {
                    warn!(
                        error = %e,
                        path = %account_path.display(),
                        "failed to read cached ACME account; registering a new account"
                    );
                }
            }
        }

        let contacts: Vec<String> = self
            .cfg
            .contact_emails
            .iter()
            .map(|email| email.trim())
            .filter(|email| !email.is_empty())
            .map(|email| {
                if email.starts_with("mailto:") {
                    email.to_string()
                } else {
                    format!("mailto:{email}")
                }
            })
            .collect();
        let contact_refs: Vec<&str> = contacts.iter().map(String::as_str).collect();

        let http = build_acme_http_client()?;
        let (account, credentials) = Account::builder_with_http(http)
            .create(
                &NewAccount {
                    contact: &contact_refs,
                    terms_of_service_agreed: self.cfg.agree_tos,
                    only_return_existing: false,
                },
                directory_url.clone(),
                None,
            )
            .await
            .map_err(|e| EdgeError::Tls(format!("ACME account registration failed: {e}")))?;

        let stored = StoredAcmeAccount {
            directory_url,
            credentials,
        };
        let encoded = serde_json::to_vec_pretty(&stored).map_err(|e| {
            EdgeError::Tls(format!("failed to serialize ACME account credentials: {e}"))
        })?;
        write_file_atomic(&account_path, &encoded, true)?;
        Ok(account)
    }

    /// Provision or renew a certificate via ACME v2 HTTP-01 and atomically persist `cert.pem`/`key.pem`.
    pub async fn provision_certificate(&self) -> Result<(String, String)> {
        ensure_cache_dir(&self.cfg.cache_dir)?;
        let account = self.load_or_create_account().await?;

        let identifiers: Vec<Identifier> = self
            .cfg
            .domains
            .iter()
            .map(|d| Identifier::Dns(d.clone()))
            .collect();
        let mut order = account
            .new_order(&NewOrder::new(&identifiers))
            .await
            .map_err(|e| EdgeError::Tls(format!("ACME new_order failed: {e}")))?;

        let mut cleanup_guard = ChallengeCleanupGuard::new(self.challenges.clone());
        {
            let mut auths = order.authorizations();
            while let Some(auth_res) = auths.next().await {
                let mut authz = auth_res
                    .map_err(|e| EdgeError::Tls(format!("ACME authorization fetch failed: {e}")))?;
                match authz.status {
                    AuthorizationStatus::Valid => continue,
                    AuthorizationStatus::Pending => {}
                    other => {
                        return Err(EdgeError::Tls(format!(
                            "ACME authorization entered unexpected status: {other:?}"
                        )));
                    }
                }

                let mut challenge = authz.challenge(ChallengeType::Http01).ok_or_else(|| {
                    EdgeError::Tls(
                        "ACME server did not offer an http-01 challenge for domain".into(),
                    )
                })?;

                let token = challenge.token.clone();
                let key_auth = challenge.key_authorization().as_str().to_string();
                self.challenges.insert(token.clone(), key_auth);
                cleanup_guard.track(token);

                challenge.set_ready().await.map_err(|e| {
                    EdgeError::Tls(format!("ACME challenge.set_ready failed: {e}"))
                })?;
            }
        }

        let retry = RetryPolicy::new()
            .initial_delay(Duration::from_millis(500))
            .timeout(Duration::from_secs(90));
        let status = order
            .poll_ready(&retry)
            .await
            .map_err(|e| EdgeError::Tls(format!("ACME order validation failed: {e}")))?;
        if status != OrderStatus::Ready {
            return Err(EdgeError::Tls(format!(
                "ACME order did not reach ready state (status: {status:?})"
            )));
        }

        drop(cleanup_guard);

        let mut params = CertificateParams::new(self.cfg.domains.clone())
            .map_err(|e| EdgeError::Tls(format!("ACME CSR parameter creation failed: {e}")))?;
        params.distinguished_name = DistinguishedName::new();
        let key_pair = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).map_err(|e| {
            EdgeError::Tls(format!("ACME ECDSA P-256 key generation failed: {e}"))
        })?;
        let csr = params
            .serialize_request(&key_pair)
            .map_err(|e| EdgeError::Tls(format!("ACME CSR serialization failed: {e}")))?;

        order
            .finalize_csr(csr.der())
            .await
            .map_err(|e| EdgeError::Tls(format!("ACME finalize_csr failed: {e}")))?;

        let cert_chain_pem = order
            .poll_certificate(&retry)
            .await
            .map_err(|e| EdgeError::Tls(format!("ACME certificate retrieval failed: {e}")))?;
        let key_pem = key_pair.serialize_pem();

        write_file_atomic(&self.key_path(), key_pem.as_bytes(), true)?;
        write_file_atomic(&self.cert_path(), cert_chain_pem.as_bytes(), false)?;

        // Verify the persisted pair is coherent before returning.
        let _ = HotReloadCertResolver::from_pem_files(&self.cert_path(), &self.key_path())?;
        info!(
            domains = ?self.cfg.domains,
            cache_dir = %self.cfg.cache_dir.display(),
            "monarr-edge provisioned and persisted ACME TLS certificate"
        );
        Ok((cert_chain_pem, key_pem))
    }
}

/// Initialize ACME-backed TLS termination (reusing a valid cached cert on restart or
/// provisioning via HTTP-01) and spawn the 6-hour background renewal loop.
pub async fn start_acme_tls(
    cfg: &EdgeTlsConfig,
    challenges: Arc<AcmeChallengeStore>,
    cancel: CancellationToken,
) -> Result<(TlsAcceptor, Arc<HotReloadCertResolver>)> {
    validate_acme_config(&cfg.acme)?;

    let manager = Arc::new(AcmeManager::new(cfg.acme.clone(), challenges));
    let cert_path = manager.cert_path();
    let key_path = manager.key_path();

    let resolver = match manager.inspect_cached_cert() {
        Some(status) if status.valid_now && status.covers_domains && !status.needs_renewal => {
            info!(
                remaining_days = status.remaining_days,
                cache_dir = %cfg.acme.cache_dir.display(),
                "monarr-edge reusing valid cached ACME TLS certificate"
            );
            HotReloadCertResolver::from_pem_files(&cert_path, &key_path)?
        }
        Some(status) if status.valid_now && status.covers_domains => {
            info!(
                remaining_days = status.remaining_days,
                renew_before_days = cfg.acme.renew_before_days,
                "cached ACME certificate is within renewal window; attempting startup renewal"
            );
            if let Err(e) = manager.provision_certificate().await {
                warn!(
                    error = %e,
                    remaining_days = status.remaining_days,
                    "startup ACME renewal failed; continuing with still-valid cached certificate"
                );
            }
            HotReloadCertResolver::from_pem_files(&cert_path, &key_path)?
        }
        _ => {
            manager.provision_certificate().await?;
            HotReloadCertResolver::from_pem_files(&cert_path, &key_path)?
        }
    };

    let acceptor = build_tls_acceptor_with_resolver(resolver.clone())?;

    let bg_manager = manager.clone();
    let bg_resolver = resolver.clone();
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(RENEWAL_CHECK_INTERVAL);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        ticker.tick().await;
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = ticker.tick() => {
                    if !bg_manager.cached_cert_needs_renewal() {
                        continue;
                    }
                    info!("monarr-edge ACME certificate due for renewal; starting HTTP-01 renewal");
                    match bg_manager.provision_certificate().await {
                        Ok(_) => {
                            if let Err(e) = bg_resolver.reload_from_pem_files(
                                &bg_manager.cert_path(),
                                &bg_manager.key_path(),
                            ) {
                                warn!(error = %e, "monarr-edge failed to hot-reload renewed ACME cert");
                            } else {
                                info!("monarr-edge hot-reloaded renewed ACME TLS certificate");
                            }
                        }
                        Err(e) => {
                            warn!(error = %e, "monarr-edge ACME renewal attempt failed; keeping current certificate");
                        }
                    }
                }
            }
        }
    });

    Ok((acceptor, resolver))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Datelike;

    fn generate_test_cert(
        domains: Vec<String>,
        not_before_offset_days: i64,
        not_after_offset_days: i64,
    ) -> (String, String) {
        let now = Utc::now();
        let nb = now + chrono::Duration::days(not_before_offset_days);
        let na = now + chrono::Duration::days(not_after_offset_days);

        let mut params = CertificateParams::new(domains).unwrap();
        params.not_before = rcgen::date_time_ymd(nb.year(), nb.month() as u8, nb.day() as u8);
        params.not_after = rcgen::date_time_ymd(na.year(), na.month() as u8, na.day() as u8);
        let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
        let cert = params.self_signed(&key).unwrap();
        (cert.pem(), key.serialize_pem())
    }

    #[test]
    fn challenge_store_insert_get_remove() {
        let store = AcmeChallengeStore::new();
        assert_eq!(store.get("tok1"), None);

        store.insert("tok1".to_string(), "tok1.thumb".to_string());
        assert_eq!(store.get("tok1").as_deref(), Some("tok1.thumb"));

        store.remove("tok1");
        assert_eq!(store.get("tok1"), None);
    }

    #[test]
    fn effective_directory_url_switches_for_staging() {
        let mut cfg = EdgeAcmeConfig::default();
        assert_eq!(
            effective_directory_url(&cfg),
            LetsEncrypt::Production.url()
        );

        cfg.staging = true;
        assert_eq!(effective_directory_url(&cfg), LetsEncrypt::Staging.url());

        cfg.directory_url = "http://127.0.0.1:14000/dir".to_string();
        assert_eq!(
            effective_directory_url(&cfg),
            "http://127.0.0.1:14000/dir"
        );
    }

    #[test]
    fn cached_cert_expiry_san_and_key_checks() {
        let tmp = tempfile::tempdir().unwrap();
        let cert_path = tmp.path().join("cert.pem");
        let key_path = tmp.path().join("key.pem");
        let now = Utc::now().timestamp();

        // Valid cert with 60 days remaining -> should reuse (no renewal needed for 30-day window)
        let (cert_pem, key_pem) =
            generate_test_cert(vec!["monarr.example.com".to_string()], -2, 60);
        write_file_atomic(&cert_path, cert_pem.as_bytes(), false).unwrap();
        write_file_atomic(&key_path, key_pem.as_bytes(), true).unwrap();

        let status = inspect_cached_certificate(
            &cert_path,
            &key_path,
            &["monarr.example.com".to_string()],
            30,
            now,
        )
        .unwrap();
        assert!(status.valid_now);
        assert!(status.covers_domains);
        assert!(!status.needs_renewal);
        assert!(status.remaining_days >= 58);

        // Domain added -> SAN mismatch triggers renewal
        let status_san = inspect_cached_certificate(
            &cert_path,
            &key_path,
            &[
                "monarr.example.com".to_string(),
                "api.example.com".to_string(),
            ],
            30,
            now,
        )
        .unwrap();
        assert!(status_san.valid_now);
        assert!(!status_san.covers_domains);
        assert!(status_san.needs_renewal);

        // Expiring in 10 days with renew_before_days = 30 -> valid now but needs renewal
        let (expiring_cert, expiring_key) =
            generate_test_cert(vec!["monarr.example.com".to_string()], -60, 10);
        write_file_atomic(&cert_path, expiring_cert.as_bytes(), false).unwrap();
        write_file_atomic(&key_path, expiring_key.as_bytes(), true).unwrap();

        let status_expiring = inspect_cached_certificate(
            &cert_path,
            &key_path,
            &["monarr.example.com".to_string()],
            30,
            now,
        )
        .unwrap();
        assert!(status_expiring.valid_now);
        assert!(status_expiring.covers_domains);
        assert!(status_expiring.needs_renewal);

        // Already expired cert -> not valid_now & needs renewal
        let (old_cert, old_key) =
            generate_test_cert(vec!["monarr.example.com".to_string()], -90, -2);
        write_file_atomic(&cert_path, old_cert.as_bytes(), false).unwrap();
        write_file_atomic(&key_path, old_key.as_bytes(), true).unwrap();

        let status_old = inspect_cached_certificate(
            &cert_path,
            &key_path,
            &["monarr.example.com".to_string()],
            30,
            now,
        )
        .unwrap();
        assert!(!status_old.valid_now);
        assert!(status_old.needs_renewal);

        // Mismatched key -> rejected with error
        let (_, wrong_key) = generate_test_cert(vec!["monarr.example.com".to_string()], -2, 60);
        write_file_atomic(&key_path, wrong_key.as_bytes(), true).unwrap();
        assert!(inspect_cached_certificate(
            &cert_path,
            &key_path,
            &["monarr.example.com".to_string()],
            30,
            now,
        )
        .is_err());
    }

    #[test]
    fn atomic_persistence_enforces_private_permissions() {
        let tmp = tempfile::tempdir().unwrap();
        let cache_dir = tmp.path().join("acme-cache");
        let secret_path = cache_dir.join("key.pem");
        let cert_path = cache_dir.join("cert.pem");

        write_file_atomic(&secret_path, b"secret-key-v1", true).unwrap();
        write_file_atomic(&secret_path, b"secret-key-v2", true).unwrap();
        write_file_atomic(&cert_path, b"public-cert", false).unwrap();

        assert_eq!(fs::read(&secret_path).unwrap(), b"secret-key-v2");
        assert_eq!(fs::read(&cert_path).unwrap(), b"public-cert");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir_mode = fs::metadata(&cache_dir).unwrap().permissions().mode() & 0o777;
            let key_mode = fs::metadata(&secret_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(dir_mode, 0o700);
            assert_eq!(key_mode, 0o600);
        }
    }

    #[test]
    fn validate_acme_config_checks_cache_dir_without_creating_it() {
        let tmp = tempfile::tempdir().unwrap();
        let non_existent = tmp.path().join("nested").join("acme");
        let cfg = EdgeAcmeConfig {
            enabled: true,
            domains: vec!["monarr.example.com".to_string()],
            agree_tos: true,
            cache_dir: non_existent.clone(),
            ..EdgeAcmeConfig::default()
        };

        assert!(validate_acme_config(&cfg).is_ok());
        assert!(
            !non_existent.exists(),
            "validate_acme_config must not create cache_dir during --check"
        );

        let file_path = tmp.path().join("not-a-dir");
        fs::write(&file_path, b"occupied").unwrap();
        let mut bad_cfg = cfg;
        bad_cfg.cache_dir = file_path;
        assert!(validate_acme_config(&bad_cfg).is_err());
    }
}
