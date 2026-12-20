use monarr_core::{MonarrError, Result, SecretVault};
use monarr_db::livetv::derive_livetv_pepper;
use monarr_kernel::{
    send_with_ssrf_redirects_with_policy, HttpClientPool, IpScopePolicy, MAX_SSRF_REDIRECT_HOPS,
};
use monarr_storage::artwork::{validate_image_magic, ArtworkStore};
use reqwest::Method;
use ring::hmac;
use std::path::PathBuf;
use std::sync::Arc;

/// Maximum per-logo payload size (`512 KiB`) to stay well within `--memory=256m` bounds.
pub const MAX_LOGO_BYTES: usize = 512 * 1024;
const LOGO_SIG_PREFIX: &str = "logo-v1:";
const LOGO_SIG_HEX_LEN: usize = 32;

/// HMAC-SHA256 signed logo cache backed by `monarr_storage::ArtworkStore` at
/// `<data_dir>/cache/livetv-logos`.
#[derive(Clone)]
pub struct LogoService {
    store: Option<ArtworkStore>,
    hmac_key: Arc<hmac::Key>,
    http: HttpClientPool,
}

impl LogoService {
    pub fn new(
        data_dir: &std::path::Path,
        max_mb: u64,
        vault: &SecretVault,
        http: HttpClientPool,
    ) -> Result<Self> {
        let pepper = derive_livetv_pepper(vault);
        let dir: PathBuf = data_dir.join("cache").join("livetv-logos");
        let store = ArtworkStore::new(dir, max_mb.max(4), pepper.as_slice())?;
        let hmac_key = Arc::new(hmac::Key::new(hmac::HMAC_SHA256, pepper.as_slice()));
        Ok(Self {
            store: Some(store),
            hmac_key,
            http,
        })
    }

    /// Construct a non-panicking disabled `LogoService` fallback when cache storage is unwritable.
    pub fn disabled(vault: &SecretVault, http: HttpClientPool) -> Self {
        let pepper = derive_livetv_pepper(vault);
        let hmac_key = Arc::new(hmac::Key::new(hmac::HMAC_SHA256, pepper.as_slice()));
        Self {
            store: None,
            hmac_key,
            http,
        }
    }

    /// Compute deterministic 32-hex-char signature: `hex(HMAC-SHA256(pepper, "logo-v1:" || logo_id))[..32]`.
    pub fn sign_logo_id(&self, logo_id: &str) -> String {
        sign_logo_id_with_key(&self.hmac_key, logo_id)
    }

    /// Constant-time verification of `logo_sig` for `logo_id`.
    pub fn verify_logo_sig(&self, logo_id: &str, logo_sig: &str) -> bool {
        verify_logo_sig_with_key(&self.hmac_key, logo_id, logo_sig)
    }

    /// Build a signed public path `/livetv/logo/{sig}/{logo_id}` without embedding client tokens.
    pub fn signed_logo_path(&self, logo_id: &str) -> String {
        let sig = self.sign_logo_id(logo_id);
        format!("/livetv/logo/{sig}/{logo_id}")
    }

    /// Fetch from local `ArtworkStore` cache or download SSRF-safely from `upstream_url`,
    /// enforcing `<=512 KiB` and JPEG/PNG/WebP magic bytes (rejecting SVG/HTML/etc.).
    /// Cache key includes the SHA-256 hash of `upstream_url` so changing a channel's logo URL
    /// invalidates the cached image cleanly.
    pub async fn get_or_fetch_logo(
        &self,
        logo_id: &str,
        upstream_url: &str,
        allow_private: bool,
    ) -> Result<(Vec<u8>, String)> {
        let Some(ref store) = self.store else {
            return fetch_and_validate_logo_bytes(&self.http, upstream_url, allow_private).await;
        };
        let cache_key = logo_cache_key(logo_id, upstream_url);
        let http = self.http.clone();
        let url = upstream_url.to_string();
        store
            .get_or_fetch(&cache_key, move || async move {
                fetch_and_validate_logo_bytes(&http, &url, allow_private).await
            })
            .await
    }

    pub async fn read_cached(&self, logo_id: &str) -> Option<(Vec<u8>, String)> {
        let store = self.store.as_ref()?;
        let cache_key = format!("livetv-logo:{logo_id}");
        store.read_cached_async(&cache_key).await
    }

    pub async fn read_cached_for_url(
        &self,
        logo_id: &str,
        upstream_url: &str,
    ) -> Option<(Vec<u8>, String)> {
        let store = self.store.as_ref()?;
        let cache_key = logo_cache_key(logo_id, upstream_url);
        store.read_cached_async(&cache_key).await
    }

    pub async fn prune_if_over_quota(&self) -> Result<usize> {
        match self.store.as_ref() {
            Some(store) => store.prune_if_over_quota_async().await,
            None => Ok(0),
        }
    }
}

/// Standalone helper: `hex(HMAC-SHA256(pepper, "logo-v1:" || logo_id))[..32]`.
pub fn sign_logo_id(pepper: &[u8; 32], logo_id: &str) -> String {
    let key = hmac::Key::new(hmac::HMAC_SHA256, pepper);
    sign_logo_id_with_key(&key, logo_id)
}

/// Standalone constant-time verification helper.
pub fn verify_logo_sig(pepper: &[u8; 32], logo_id: &str, logo_sig: &str) -> bool {
    let key = hmac::Key::new(hmac::HMAC_SHA256, pepper);
    verify_logo_sig_with_key(&key, logo_id, logo_sig)
}

fn sign_logo_id_with_key(key: &hmac::Key, logo_id: &str) -> String {
    let mut msg = Vec::with_capacity(LOGO_SIG_PREFIX.len() + logo_id.len());
    msg.extend_from_slice(LOGO_SIG_PREFIX.as_bytes());
    msg.extend_from_slice(logo_id.as_bytes());
    let tag = hmac::sign(key, &msg);
    hex::encode(&tag.as_ref()[..LOGO_SIG_HEX_LEN / 2])
}

fn verify_logo_sig_with_key(key: &hmac::Key, logo_id: &str, logo_sig: &str) -> bool {
    let sig_trimmed = logo_sig.trim();
    if sig_trimmed.len() != LOGO_SIG_HEX_LEN {
        return false;
    }
    let Ok(provided) = hex::decode(sig_trimmed) else {
        return false;
    };
    let mut msg = Vec::with_capacity(LOGO_SIG_PREFIX.len() + logo_id.len());
    msg.extend_from_slice(LOGO_SIG_PREFIX.as_bytes());
    msg.extend_from_slice(logo_id.as_bytes());
    let expected = hmac::sign(key, &msg);
    let expected_prefix = &expected.as_ref()[..LOGO_SIG_HEX_LEN / 2];
    if expected_prefix.len() != provided.len() {
        return false;
    }
    let diff = expected_prefix
        .iter()
        .zip(provided.iter())
        .fold(0u8, |acc, (a, b)| acc | (a ^ b));
    diff == 0
}

/// Download a remote logo via SSRF-pinned HTTP redirects, capping size at `512 KiB`
/// and validating JPEG/PNG/WebP magic bytes (strictly rejecting SVG/HTML/XML).
pub async fn fetch_and_validate_logo_bytes(
    http: &HttpClientPool,
    upstream_url: &str,
    allow_private: bool,
) -> Result<(Vec<u8>, String)> {
    let policy = if allow_private {
        IpScopePolicy::AllowPrivateButBlockMetadata
    } else {
        IpScopePolicy::PublicOnly
    };
    let mut resp = send_with_ssrf_redirects_with_policy(
        http,
        Method::GET,
        upstream_url,
        policy,
        false,
        MAX_SSRF_REDIRECT_HOPS,
        |rb, _| rb,
    )
    .await?;

    if !resp.status().is_success() {
        return Err(MonarrError::Network(format!(
            "upstream logo returned HTTP {}",
            resp.status().as_u16()
        )));
    }

    if let Some(cl) = resp.content_length() {
        if cl > MAX_LOGO_BYTES as u64 {
            return Err(MonarrError::Parse(format!(
                "logo payload ({cl} bytes) exceeds {MAX_LOGO_BYTES} byte cap"
            )));
        }
    }

    let mut buf = Vec::with_capacity(16 * 1024);
    while let Some(chunk) = resp.chunk().await.map_err(|e| {
        MonarrError::Network(format!(
            "logo download failed: {}",
            monarr_kernel::redact_error(&e)
        ))
    })? {
        if buf.len().saturating_add(chunk.len()) > MAX_LOGO_BYTES {
            return Err(MonarrError::Parse(format!(
                "logo payload exceeds {MAX_LOGO_BYTES} byte cap"
            )));
        }
        buf.extend_from_slice(&chunk);
    }

    let verified_ct = validate_logo_bytes(&buf)?;
    Ok((buf, verified_ct.to_string()))
}

/// Validate raw logo bytes against size cap and raster magic headers (JPEG/PNG/WebP only).
pub fn validate_logo_bytes(bytes: &[u8]) -> Result<&'static str> {
    if bytes.is_empty() {
        return Err(MonarrError::Parse("empty logo payload".into()));
    }
    if bytes.len() > MAX_LOGO_BYTES {
        return Err(MonarrError::Parse(format!(
            "logo payload ({} bytes) exceeds {MAX_LOGO_BYTES} byte cap",
            bytes.len()
        )));
    }
    validate_image_magic(bytes).ok_or_else(|| {
        MonarrError::Parse(
            "logo rejected: only JPEG, PNG, and WebP raster images are allowed (SVG/HTML blocked)"
                .into(),
        )
    })
}

pub fn logo_cache_key(logo_id: &str, upstream_url: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(upstream_url.trim().as_bytes());
    let digest = hex::encode(h.finalize());
    format!("livetv-logo:{logo_id}:{}", &digest[..16])
}
