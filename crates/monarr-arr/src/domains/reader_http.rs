//! Explicit, opt-in HTTP transport for Komga and Audiobookshelf reader delivery.
//!
//! Satisfies [`ReaderDeliveryTransport`] for a single explicitly pinned account,
//! instance, and base URL using the shared `reqwest` [`HttpClientPool`]. Performs
//! no background activity, no automatic outbound requests, and no progress edits.

use async_trait::async_trait;
use monarr_core::{canonicalize_ip, redact_url_secrets, MonarrError, Result, SecretString};
use monarr_kernel::{
    read_bounded_bytes, read_bounded_json, redact_error, validate_http_url_with_policy,
    HttpClientPool, IpScopePolicy,
};
use reqwest::header::{HeaderName, HeaderValue, AUTHORIZATION};
use reqwest::Method;
use serde_json::Value;
use std::fmt;
use std::net::IpAddr;
use std::time::Duration;
use url::Url;

use super::reader_delivery::{
    ReaderDeliveryTransport, ReaderProduct, ReaderReadback, ReaderTarget,
};
use super::reader_observation::ReaderExpectation;

pub const MAX_READER_RESPONSE_BYTES: usize = 1024 * 1024;
pub const MAX_READER_SCAN_RESPONSE_BYTES: usize = 64 * 1024;
pub const DEFAULT_READER_TIMEOUT: Duration = Duration::from_secs(15);
pub const MAX_READER_TIMEOUT: Duration = Duration::from_secs(30);

const KOMGA_API_KEY_HEADER: HeaderName = HeaderName::from_static("x-api-key");

/// Authentication credential for a pinned reader instance.
#[derive(Clone)]
pub enum ReaderHttpAuth {
    KomgaApiKey(SecretString),
    AudiobookshelfBearer(SecretString),
}

impl ReaderHttpAuth {
    fn expected_product(&self) -> ReaderProduct {
        match self {
            Self::KomgaApiKey(_) => ReaderProduct::Komga,
            Self::AudiobookshelfBearer(_) => ReaderProduct::Audiobookshelf,
        }
    }

    fn header_pair(&self) -> Result<(HeaderName, HeaderValue)> {
        match self {
            Self::KomgaApiKey(secret) => {
                let raw = validate_credential_secret("Komga API key", secret)?;
                let value = HeaderValue::from_str(raw).map_err(|_| {
                    MonarrError::Config("Komga API key contains invalid header characters".into())
                })?;
                Ok((KOMGA_API_KEY_HEADER, value))
            }
            Self::AudiobookshelfBearer(secret) => {
                let raw = validate_credential_secret("Audiobookshelf bearer token", secret)?;
                let bearer = format!("Bearer {raw}");
                let value = HeaderValue::from_str(&bearer).map_err(|_| {
                    MonarrError::Config(
                        "Audiobookshelf bearer token contains invalid header characters".into(),
                    )
                })?;
                Ok((AUTHORIZATION, value))
            }
        }
    }
}

impl fmt::Debug for ReaderHttpAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::KomgaApiKey(_) => f.write_str("KomgaApiKey([REDACTED])"),
            Self::AudiobookshelfBearer(_) => f.write_str("AudiobookshelfBearer([REDACTED])"),
        }
    }
}

/// Explicit network scope for outbound reader HTTP requests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReaderTransportScope {
    /// Authenticated HTTPS to globally routable public hosts only.
    HttpsPublic,
    /// Authenticated HTTPS allowing private/LAN hosts while blocking link-local and metadata.
    HttpsPrivateLan,
    /// Explicit loopback fixture mode (`http://` or `https://` on `127.0.0.1`, `::1`, or `localhost`).
    LoopbackFixture,
}

/// Explicit configuration for a single pinned reader instance.
///
/// Intentionally has no `Default`: callers must pin principal, instance, product,
/// base URL, credentials, and network scope explicitly.
#[derive(Clone)]
pub struct ReaderHttpConfig {
    pub principal: String,
    pub instance: String,
    pub product: ReaderProduct,
    pub base_url: String,
    pub auth: ReaderHttpAuth,
    pub scope: ReaderTransportScope,
    pub allow_library_scan: bool,
    pub pinned_identity: Option<String>,
    pub timeout: Duration,
}

impl ReaderHttpConfig {
    pub fn komga(
        principal: impl Into<String>,
        instance: impl Into<String>,
        base_url: impl Into<String>,
        api_key: impl Into<SecretString>,
        scope: ReaderTransportScope,
    ) -> Self {
        Self {
            principal: principal.into(),
            instance: instance.into(),
            product: ReaderProduct::Komga,
            base_url: base_url.into(),
            auth: ReaderHttpAuth::KomgaApiKey(api_key.into()),
            scope,
            allow_library_scan: false,
            pinned_identity: None,
            timeout: DEFAULT_READER_TIMEOUT,
        }
    }

    pub fn audiobookshelf(
        principal: impl Into<String>,
        instance: impl Into<String>,
        base_url: impl Into<String>,
        bearer_token: impl Into<SecretString>,
        scope: ReaderTransportScope,
    ) -> Self {
        Self {
            principal: principal.into(),
            instance: instance.into(),
            product: ReaderProduct::Audiobookshelf,
            base_url: base_url.into(),
            auth: ReaderHttpAuth::AudiobookshelfBearer(bearer_token.into()),
            scope,
            allow_library_scan: false,
            pinned_identity: None,
            timeout: DEFAULT_READER_TIMEOUT,
        }
    }

    pub fn with_library_scan_opt_in(mut self, allow: bool) -> Self {
        self.allow_library_scan = allow;
        self
    }

    pub fn with_pinned_identity(mut self, identity: impl Into<String>) -> Self {
        self.pinned_identity = Some(identity.into());
        self
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }
}

impl fmt::Debug for ReaderHttpConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReaderHttpConfig")
            .field("principal", &self.principal)
            .field("instance", &self.instance)
            .field("product", &self.product)
            .field("base_url", &redact_url_secrets(&self.base_url))
            .field("auth", &self.auth)
            .field("scope", &self.scope)
            .field("allow_library_scan", &self.allow_library_scan)
            .field("pinned_identity", &self.pinned_identity)
            .field("timeout", &self.timeout)
            .finish()
    }
}

/// Explicitly invoked HTTP transport implementing [`ReaderDeliveryTransport`]
/// for a single pinned Komga or Audiobookshelf instance.
#[derive(Clone)]
pub struct ReaderHttpTransport {
    config: ReaderHttpConfig,
    pool: HttpClientPool,
}

impl fmt::Debug for ReaderHttpTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReaderHttpTransport")
            .field("config", &self.config)
            .finish()
    }
}

impl ReaderHttpTransport {
    /// Construct a transport handle using the shared `HttpClientPool`.
    /// Validates configuration upfront and performs zero network or background activity.
    pub fn new(config: ReaderHttpConfig) -> Result<Self> {
        let pool = HttpClientPool::try_shared()?.clone();
        Self::with_pool(config, pool)
    }

    /// Construct a transport handle with an explicit `HttpClientPool`.
    pub fn with_pool(config: ReaderHttpConfig, pool: HttpClientPool) -> Result<Self> {
        validate_config(&config)?;
        Ok(Self { config, pool })
    }

    pub fn config(&self) -> &ReaderHttpConfig {
        &self.config
    }

    fn verify_call(&self, target: &ReaderTarget, expectation: &ReaderExpectation) -> Result<Url> {
        let base_url = validate_config(&self.config)?;

        if !target.has_complete_identity() {
            return Err(MonarrError::Policy(
                "reader target must have complete non-blank identity".into(),
            ));
        }

        let expectation_product = ReaderProduct::from(expectation);
        if expectation_product == ReaderProduct::Calibre || target.product == ReaderProduct::Calibre
        {
            return Err(MonarrError::Policy(
                "calibre is separate and not supported by reader_http transport".into(),
            ));
        }

        if target.principal != self.config.principal
            || target.instance != self.config.instance
            || target.product != self.config.product
            || expectation_product != self.config.product
        {
            return Err(MonarrError::Policy(
                "reader target does not match pinned principal, instance, or product".into(),
            ));
        }

        if let Some(ref pinned_id) = self.config.pinned_identity {
            if target.identity != *pinned_id {
                return Err(MonarrError::Policy(
                    "reader target identity does not match pinned identity".into(),
                ));
            }
        }

        let expected_target = ReaderTarget::from_expectation(
            &target.principal,
            &target.instance,
            target.edition.clone(),
            &target.identity,
            expectation,
        );
        if target.remote_item != expected_target.remote_item {
            return Err(MonarrError::Policy(
                "reader target remote_item does not match expectation".into(),
            ));
        }

        match expectation {
            ReaderExpectation::Komga { library, book, .. } => {
                validate_path_segment(library)?;
                validate_path_segment(book)?;
            }
            ReaderExpectation::Audiobookshelf { library, item, .. } => {
                validate_path_segment(library)?;
                validate_path_segment(item)?;
            }
            ReaderExpectation::Calibre { .. } => {
                return Err(MonarrError::Policy(
                    "calibre is separate and not supported by reader_http transport".into(),
                ));
            }
        }

        Ok(base_url)
    }

    fn verify_read_delivery(
        &self,
        target: &ReaderTarget,
        expectation: &ReaderExpectation,
    ) -> Result<Url> {
        let base_url = self.verify_call(target, expectation)?;
        let Some(ref pinned_id) = self.config.pinned_identity else {
            return Err(MonarrError::Policy(
                "reader delivery requires an exact nonempty pinned identity".into(),
            ));
        };
        if pinned_id.trim().is_empty() || target.identity != *pinned_id {
            return Err(MonarrError::Policy(
                "reader target identity does not match pinned identity".into(),
            ));
        }
        Ok(base_url)
    }

    fn verify_write_delivery(
        &self,
        target: &ReaderTarget,
        expectation: &ReaderExpectation,
    ) -> Result<Url> {
        let base_url = self.verify_read_delivery(target, expectation)?;
        if !self.config.allow_library_scan {
            return Err(MonarrError::Policy(
                "library scan refresh requires explicit opt-in".into(),
            ));
        }

        match expectation {
            ReaderExpectation::Komga { library, .. } => {
                build_endpoint_url(&base_url, &["api", "v1", "libraries", library, "scan"])
            }
            ReaderExpectation::Audiobookshelf { library, .. } => {
                build_endpoint_url(&base_url, &["api", "libraries", library, "scan"])
            }
            ReaderExpectation::Calibre { .. } => Err(MonarrError::Policy(
                "calibre is separate and not supported by reader_http transport".into(),
            )),
        }
    }

    async fn send_request(&self, method: Method, url: Url) -> Result<reqwest::Response> {
        let (header_name, header_value) = self.config.auth.header_pair()?;
        let client = match self.config.scope {
            ReaderTransportScope::HttpsPublic => self.pool.no_redirect_ssrf(),
            ReaderTransportScope::HttpsPrivateLan | ReaderTransportScope::LoopbackFixture => {
                self.pool.no_redirect_lan_safe()
            }
        };

        let resp = client
            .request(method, url)
            .header(header_name, header_value)
            .timeout(self.config.timeout)
            .send()
            .await
            .map_err(|e| MonarrError::Network(redact_error(&e)))?;

        if resp.status().is_redirection() {
            return Err(MonarrError::Policy(format!(
                "reader transport refused redirect status {} from '{}'",
                resp.status().as_u16(),
                redact_url_secrets(resp.url().as_str())
            )));
        }

        if !resp.status().is_success() {
            return Err(MonarrError::Network(format!(
                "reader HTTP {} from '{}'",
                resp.status().as_u16(),
                redact_url_secrets(resp.url().as_str())
            )));
        }

        Ok(resp)
    }

    async fn get_json(&self, url: Url) -> Result<Value> {
        let resp = self.send_request(Method::GET, url).await?;
        read_bounded_json::<Value>(resp, MAX_READER_RESPONSE_BYTES).await
    }
}

#[async_trait]
impl ReaderDeliveryTransport for ReaderHttpTransport {
    fn authorize_delivery(
        &self,
        target: &ReaderTarget,
        expectation: &ReaderExpectation,
    ) -> Result<()> {
        self.verify_write_delivery(target, expectation).map(|_| ())
    }

    fn authorize_readback(
        &self,
        target: &ReaderTarget,
        expectation: &ReaderExpectation,
    ) -> Result<()> {
        self.verify_read_delivery(target, expectation).map(|_| ())
    }

    async fn refresh(&self, target: &ReaderTarget, expectation: &ReaderExpectation) -> Result<()> {
        let scan_url = self.verify_write_delivery(target, expectation)?;
        let resp = self.send_request(Method::POST, scan_url).await?;
        let _ = read_bounded_bytes(resp, MAX_READER_SCAN_RESPONSE_BYTES).await?;
        Ok(())
    }

    async fn readback(
        &self,
        target: &ReaderTarget,
        expectation: &ReaderExpectation,
    ) -> Result<ReaderReadback> {
        let base_url = self.verify_read_delivery(target, expectation)?;

        match expectation {
            ReaderExpectation::Komga { book, .. } => {
                let book_url = build_endpoint_url(&base_url, &["api", "v1", "books", book])?;
                let primary = self.get_json(book_url).await?;
                Ok(ReaderReadback {
                    primary,
                    progress: None,
                })
            }
            ReaderExpectation::Audiobookshelf { item, .. } => {
                let mut item_url = build_endpoint_url(&base_url, &["api", "items", item])?;
                item_url.query_pairs_mut().append_pair("expanded", "1");
                let progress_url = build_endpoint_url(&base_url, &["api", "me", "progress", item])?;
                let primary = self.get_json(item_url).await?;
                let progress = self.get_json(progress_url).await?;
                Ok(ReaderReadback {
                    primary,
                    progress: Some(progress),
                })
            }
            ReaderExpectation::Calibre { .. } => Err(MonarrError::Policy(
                "calibre is separate and not supported by reader_http transport".into(),
            )),
        }
    }
}

fn validate_credential_secret<'a>(label: &str, secret: &'a SecretString) -> Result<&'a str> {
    let raw = secret.expose_secret();
    if raw.trim().is_empty() {
        return Err(MonarrError::Config(format!("{label} must not be empty")));
    }
    if raw.contains(['\r', '\n', '\0']) {
        return Err(MonarrError::Config(format!(
            "{label} must not contain control characters"
        )));
    }
    Ok(raw)
}

fn validate_config(config: &ReaderHttpConfig) -> Result<Url> {
    if config.principal.trim().is_empty() || config.instance.trim().is_empty() {
        return Err(MonarrError::Config(
            "pinned principal and instance must not be empty".into(),
        ));
    }
    if config.product == ReaderProduct::Calibre {
        return Err(MonarrError::Policy(
            "calibre is separate and not supported by reader_http transport".into(),
        ));
    }
    if config.auth.expected_product() != config.product {
        return Err(MonarrError::Config(
            "reader auth credential type does not match configured product".into(),
        ));
    }
    let _ = config.auth.header_pair()?;
    if config.timeout.is_zero() || config.timeout > MAX_READER_TIMEOUT {
        return Err(MonarrError::Config(format!(
            "reader timeout must be between 1ns and {}s",
            MAX_READER_TIMEOUT.as_secs()
        )));
    }
    if let Some(ref pinned_id) = config.pinned_identity {
        if pinned_id.trim().is_empty() {
            return Err(MonarrError::Config(
                "pinned_identity must not be blank when set".into(),
            ));
        }
    }
    validate_base_url(&config.base_url, config.scope)
}

pub(super) fn validate_base_url(raw: &str, scope: ReaderTransportScope) -> Result<Url> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(MonarrError::Config(
            "reader base URL must not be empty".into(),
        ));
    }

    let parsed = Url::parse(trimmed).map_err(|e| {
        MonarrError::Policy(format!(
            "invalid reader base URL '{}': {e}",
            redact_url_secrets(trimmed)
        ))
    })?;

    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(MonarrError::Policy(
            "reader base URL must not contain userinfo".into(),
        ));
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err(MonarrError::Policy(
            "reader base URL must not contain query or fragment".into(),
        ));
    }

    let policy = match scope {
        ReaderTransportScope::HttpsPublic => {
            if parsed.scheme() != "https" {
                return Err(MonarrError::Policy(
                    "reader base URL must use https for public scope".into(),
                ));
            }
            IpScopePolicy::PublicOnly
        }
        ReaderTransportScope::HttpsPrivateLan => {
            if parsed.scheme() != "https" {
                return Err(MonarrError::Policy(
                    "reader base URL must use https for private LAN scope".into(),
                ));
            }
            IpScopePolicy::AllowPrivateButBlockMetadata
        }
        ReaderTransportScope::LoopbackFixture => {
            if !matches!(parsed.scheme(), "http" | "https") {
                return Err(MonarrError::Policy(
                    "reader loopback fixture URL must use http or https".into(),
                ));
            }
            let host = parsed
                .host_str()
                .ok_or_else(|| MonarrError::Policy("reader base URL missing host".into()))?;
            if !is_loopback_host(host) {
                return Err(MonarrError::Policy(
                    "loopback fixture scope only permits localhost, 127.0.0.1, or ::1".into(),
                ));
            }
            IpScopePolicy::AllowPrivateButBlockMetadata
        }
    };

    validate_http_url_with_policy(parsed.as_str(), policy)
}

fn is_loopback_host(host: &str) -> bool {
    let clean = host.trim().trim_matches(['[', ']']).trim_end_matches('.');
    // Require literal loopback IP (127.0.0.1 / ::1) so DNS/hosts overrides on "localhost"
    // cannot steer LoopbackFixture requests onto private LAN hosts.
    clean
        .parse::<IpAddr>()
        .is_ok_and(|ip| canonicalize_ip(ip).is_loopback())
}

fn validate_path_segment(segment: &str) -> Result<&str> {
    if segment.trim().is_empty() {
        return Err(MonarrError::Policy(
            "reader path segment must not be empty".into(),
        ));
    }
    if segment == "." || segment == ".." {
        return Err(MonarrError::Policy(
            "reader path segment must not be '.' or '..'".into(),
        ));
    }
    if segment.chars().any(|c| c.is_control()) || segment.contains(['/', '\\', '?', '#']) {
        return Err(MonarrError::Policy(
            "reader path segment contains disallowed characters".into(),
        ));
    }
    Ok(segment)
}

pub(super) fn build_endpoint_url(base_url: &Url, segments: &[&str]) -> Result<Url> {
    let mut url = base_url.clone();
    {
        let mut path_segments = url.path_segments_mut().map_err(|_| {
            MonarrError::Policy("reader base URL cannot be a base for path segments".into())
        })?;
        path_segments.pop_if_empty();
        for seg in segments {
            let validated = validate_path_segment(seg)?;
            path_segments.push(validated);
        }
    }
    if url.query().is_some()
        || url.fragment().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(MonarrError::Policy(
            "constructed reader URL unexpectedly contains query, fragment, or userinfo".into(),
        ));
    }
    Ok(url)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domains::reader_delivery::{
        ReaderDelivery, ReaderDeliveryOutcome, ReaderDeliveryRequest,
    };
    use chrono::Utc;
    use monarr_core::{CatalogItem, MediaKind, MonarrEvent};
    use monarr_db::{Database, MediaFileEntry};
    use std::collections::HashMap;
    use std::path::Path;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[derive(Debug, Clone)]
    struct RecordedRequest {
        method: String,
        path: String,
        headers: HashMap<String, String>,
    }

    #[derive(Clone)]
    struct MockResponse {
        status_line: String,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    }

    impl MockResponse {
        fn json(status: u16, value: &Value) -> Self {
            Self {
                status_line: format!("HTTP/1.1 {status} OK"),
                headers: vec![("Content-Type".into(), "application/json".into())],
                body: serde_json::to_vec(value).unwrap(),
            }
        }

        fn empty(status: u16) -> Self {
            Self {
                status_line: format!("HTTP/1.1 {status} OK"),
                headers: vec![],
                body: Vec::new(),
            }
        }

        fn redirect(location: &str) -> Self {
            Self {
                status_line: "HTTP/1.1 302 Found".into(),
                headers: vec![("Location".into(), location.into())],
                body: Vec::new(),
            }
        }
    }

    async fn spawn_loopback_server<F>(handler: F) -> (String, Arc<Mutex<Vec<RecordedRequest>>>)
    where
        F: Fn(&RecordedRequest) -> MockResponse + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let recorded_clone = Arc::clone(&recorded);
        let handler = Arc::new(handler);

        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let recorded = Arc::clone(&recorded_clone);
                let handler = Arc::clone(&handler);
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    loop {
                        let Ok(n) = socket.read(&mut tmp).await else {
                            return;
                        };
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                            break;
                        }
                    }

                    let raw = String::from_utf8_lossy(&buf);
                    let mut lines = raw.split("\r\n");
                    let request_line = lines.next().unwrap_or("");
                    let mut parts = request_line.split_whitespace();
                    let method = parts.next().unwrap_or("").to_string();
                    let path = parts.next().unwrap_or("").to_string();

                    let mut headers = HashMap::new();
                    for line in lines {
                        if line.is_empty() {
                            break;
                        }
                        if let Some((k, v)) = line.split_once(':') {
                            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
                        }
                    }

                    let req = RecordedRequest {
                        method,
                        path,
                        headers,
                    };
                    let resp = handler(&req);
                    recorded.lock().unwrap().push(req);

                    let mut out = format!(
                        "{}\r\nContent-Length: {}\r\nConnection: close\r\n",
                        resp.status_line,
                        resp.body.len()
                    );
                    for (k, v) in resp.headers {
                        out.push_str(&format!("{k}: {v}\r\n"));
                    }
                    out.push_str("\r\n");
                    let _ = socket.write_all(out.as_bytes()).await;
                    let _ = socket.write_all(&resp.body).await;
                    let _ = socket.shutdown().await;
                });
            }
        });

        (format!("http://127.0.0.1:{}", addr.port()), recorded)
    }

    async fn seed_committed_media(
        db: &Database,
        root: &Path,
        item_id: &str,
        filename: &str,
    ) -> Result<(String, [u8; 32])> {
        let now = Utc::now();
        let item = CatalogItem {
            id: item_id.into(),
            kind: MediaKind::Book,
            title: "Reader Test".into(),
            year: None,
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: root.to_owned(),
            status: "available".into(),
            metadata_json: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_item(&item).await?;

        let file_path = root.join(filename);
        std::fs::write(&file_path, b"reader-payload")?;
        let meta = std::fs::metadata(&file_path)?;
        let file = MediaFileEntry::discovered(&item.id, file_path, &meta);
        let media_file_id = db.insert_media_file(&file).await?;
        let rev = Database::capture_media_revision(&file).await?;
        let rev_bytes = hex::decode(rev.sha256())
            .map_err(|e| MonarrError::Internal(format!("invalid revision hex: {e}")))?;
        let revision: [u8; 32] = rev_bytes
            .try_into()
            .map_err(|_| MonarrError::Internal("revision digest must be 32 bytes".into()))?;

        let fid = media_file_id.clone();
        db.with_conn(move |conn| Database::reserve_import_effect(conn, &fid))
            .await?;
        let event = MonarrEvent::FileImported {
            catalog_item_id: item.id,
            kind: item.kind,
            source_path: root.join("downloads").join(filename),
            dest_path: file.path,
            hardlinked: false,
            media_file_id: Some(media_file_id.clone()),
            is_upgrade: false,
            quality_label: None,
            release_group: None,
            custom_format_score: None,
            season: None,
            episode: None,
            at: file.imported_at,
        };
        db.record_import_event(&event).await?;
        assert!(
            db.finish_import_effect(&media_file_id, "done", None)
                .await?
        );

        Ok((media_file_id, revision))
    }

    #[tokio::test]
    async fn audiobookshelf_refresh_and_readback_progress_uses_bearer_and_isolated_paths(
    ) -> Result<()> {
        let (base_url, recorded) =
            spawn_loopback_server(|req| match (req.method.as_str(), req.path.as_str()) {
                ("POST", "/api/libraries/lib-audio/scan") => MockResponse::empty(200),
                ("GET", "/api/items/item-9?expanded=1") => MockResponse::json(
                    200,
                    &serde_json::json!({
                        "id": "item-9",
                        "libraryId": "lib-audio",
                        "media": { "duration": 600.0 }
                    }),
                ),
                ("GET", "/api/me/progress/item-9") => MockResponse::json(
                    200,
                    &serde_json::json!({
                        "libraryItemId": "item-9",
                        "duration": 600.0,
                        "currentTime": 120.0,
                        "isFinished": false
                    }),
                ),
                _ => MockResponse::empty(404),
            })
            .await;

        let config = ReaderHttpConfig::audiobookshelf(
            "user-a",
            "abs-main",
            base_url,
            "abs-secret-token",
            ReaderTransportScope::LoopbackFixture,
        )
        .with_library_scan_opt_in(true)
        .with_pinned_identity("asin:B001");
        let transport = ReaderHttpTransport::new(config)?;

        let dir = tempfile::tempdir()?;
        let db = Database::open_in_memory()?;
        let (media_file_id, revision) =
            seed_committed_media(&db, dir.path(), "abs-book-1", "book.m4b").await?;

        let expectation = ReaderExpectation::Audiobookshelf {
            library: "lib-audio".into(),
            item: "item-9".into(),
            duration_ms: 600_000,
            progress_ms: 120_000,
        };
        let target =
            ReaderTarget::from_expectation("user-a", "abs-main", None, "asin:B001", &expectation);
        let delivery = ReaderDelivery::new(db, transport);
        let outcome = delivery
            .deliver(&ReaderDeliveryRequest {
                media_file_id,
                revision: Some(revision),
                target,
                expectation,
            })
            .await?;

        assert_eq!(outcome, ReaderDeliveryOutcome::Confirmed);

        let reqs = recorded.lock().unwrap();
        assert_eq!(reqs.len(), 3);
        assert_eq!(reqs[0].method, "POST");
        assert_eq!(reqs[0].path, "/api/libraries/lib-audio/scan");
        assert_eq!(reqs[1].method, "GET");
        assert_eq!(reqs[1].path, "/api/items/item-9?expanded=1");
        assert_eq!(reqs[2].method, "GET");
        assert_eq!(reqs[2].path, "/api/me/progress/item-9");
        for req in reqs.iter() {
            assert_eq!(
                req.headers.get("authorization").map(String::as_str),
                Some("Bearer abs-secret-token")
            );
            assert!(!req.headers.contains_key("x-api-key"));
        }
        Ok(())
    }

    #[tokio::test]
    async fn komga_refresh_and_readback_progress_uses_x_api_key_and_isolated_paths() -> Result<()> {
        let (base_url, recorded) =
            spawn_loopback_server(|req| match (req.method.as_str(), req.path.as_str()) {
                ("POST", "/api/v1/libraries/lib-1/scan") => MockResponse::empty(202),
                ("GET", "/api/v1/books/book-1") => MockResponse::json(
                    200,
                    &serde_json::json!({
                        "id": "book-1",
                        "libraryId": "lib-1",
                        "seriesId": "series-1",
                        "media": { "pagesCount": 100 },
                        "readProgress": { "page": 45, "completed": false }
                    }),
                ),
                _ => MockResponse::empty(404),
            })
            .await;

        let config = ReaderHttpConfig::komga(
            "user-a",
            "komga-main",
            base_url,
            "komga-secret-key",
            ReaderTransportScope::LoopbackFixture,
        )
        .with_library_scan_opt_in(true)
        .with_pinned_identity("isbn:978000");
        let transport = ReaderHttpTransport::new(config)?;

        let dir = tempfile::tempdir()?;
        let db = Database::open_in_memory()?;
        let (media_file_id, revision) =
            seed_committed_media(&db, dir.path(), "komga-book-1", "book.cbz").await?;

        let expectation = ReaderExpectation::Komga {
            library: "lib-1".into(),
            series: "series-1".into(),
            book: "book-1".into(),
            page_count: 100,
            saved_page: 45,
        };
        let target = ReaderTarget::from_expectation(
            "user-a",
            "komga-main",
            Some("cbz".into()),
            "isbn:978000",
            &expectation,
        );
        let delivery = ReaderDelivery::new(db, transport);
        let outcome = delivery
            .deliver(&ReaderDeliveryRequest {
                media_file_id,
                revision: Some(revision),
                target,
                expectation,
            })
            .await?;

        assert_eq!(outcome, ReaderDeliveryOutcome::Confirmed);

        let reqs = recorded.lock().unwrap();
        assert_eq!(reqs.len(), 2);
        assert_eq!(reqs[0].method, "POST");
        assert_eq!(reqs[0].path, "/api/v1/libraries/lib-1/scan");
        assert_eq!(reqs[1].method, "GET");
        assert_eq!(reqs[1].path, "/api/v1/books/book-1");
        for req in reqs.iter() {
            assert_eq!(
                req.headers.get("x-api-key").map(String::as_str),
                Some("komga-secret-key")
            );
            assert!(!req.headers.contains_key("authorization"));
        }
        Ok(())
    }

    #[tokio::test]
    async fn read_only_mode_allows_get_readback_and_rejects_scan_without_opt_in() -> Result<()> {
        let (base_url, recorded) =
            spawn_loopback_server(|req| match (req.method.as_str(), req.path.as_str()) {
                ("GET", "/api/v1/books/book-ro") => MockResponse::json(
                    200,
                    &serde_json::json!({
                        "id": "book-ro",
                        "libraryId": "lib-1",
                        "seriesId": "series-1",
                        "media": { "pagesCount": 50 },
                        "readProgress": { "page": 10, "completed": false }
                    }),
                ),
                _ => MockResponse::empty(404),
            })
            .await;

        let config = ReaderHttpConfig::komga(
            "user-a",
            "komga-main",
            base_url,
            "komga-ro-key",
            ReaderTransportScope::LoopbackFixture,
        )
        .with_pinned_identity("isbn:ro");
        assert!(!config.allow_library_scan);
        let transport = ReaderHttpTransport::new(config)?;

        let expectation = ReaderExpectation::Komga {
            library: "lib-1".into(),
            series: "series-1".into(),
            book: "book-ro".into(),
            page_count: 50,
            saved_page: 10,
        };
        let target =
            ReaderTarget::from_expectation("user-a", "komga-main", None, "isbn:ro", &expectation);

        let err = transport.refresh(&target, &expectation).await.unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)));
        assert_eq!(recorded.lock().unwrap().len(), 0);

        let readback = transport.readback(&target, &expectation).await?;
        assert!(expectation.matches_readback(&readback.primary, readback.progress.as_ref()));
        assert_eq!(recorded.lock().unwrap().len(), 1);
        assert_eq!(recorded.lock().unwrap()[0].method, "GET");
        Ok(())
    }

    #[tokio::test]
    async fn rejects_readback_progress_mismatch() -> Result<()> {
        let (base_url, _) =
            spawn_loopback_server(|req| match (req.method.as_str(), req.path.as_str()) {
                ("POST", "/api/v1/libraries/lib-1/scan") => MockResponse::empty(200),
                ("GET", "/api/v1/books/book-mismatch") => MockResponse::json(
                    200,
                    &serde_json::json!({
                        "id": "book-mismatch",
                        "libraryId": "lib-1",
                        "seriesId": "series-1",
                        "media": { "pagesCount": 100 },
                        "readProgress": { "page": 1, "completed": false }
                    }),
                ),
                _ => MockResponse::empty(404),
            })
            .await;

        let config = ReaderHttpConfig::komga(
            "user-a",
            "komga-main",
            base_url,
            "komga-key",
            ReaderTransportScope::LoopbackFixture,
        )
        .with_library_scan_opt_in(true)
        .with_pinned_identity("isbn:mismatch");
        let transport = ReaderHttpTransport::new(config)?;

        let dir = tempfile::tempdir()?;
        let db = Database::open_in_memory()?;
        let (media_file_id, revision) =
            seed_committed_media(&db, dir.path(), "komga-mismatch", "mismatch.cbz").await?;

        let expectation = ReaderExpectation::Komga {
            library: "lib-1".into(),
            series: "series-1".into(),
            book: "book-mismatch".into(),
            page_count: 100,
            saved_page: 42,
        };
        let target = ReaderTarget::from_expectation(
            "user-a",
            "komga-main",
            None,
            "isbn:mismatch",
            &expectation,
        );
        let delivery = ReaderDelivery::new(db, transport);
        let outcome = delivery
            .deliver(&ReaderDeliveryRequest {
                media_file_id,
                revision: Some(revision),
                target,
                expectation,
            })
            .await?;

        assert_eq!(outcome, ReaderDeliveryOutcome::ReadbackMismatch);
        Ok(())
    }

    #[tokio::test]
    async fn rejects_redirects_without_following() -> Result<()> {
        let (target_url, target_hits) = spawn_loopback_server(|_| MockResponse::empty(200)).await;
        let redirect_target = format!("{target_url}/evil");
        let (base_url, redirect_hits) =
            spawn_loopback_server(move |_| MockResponse::redirect(&redirect_target)).await;

        let config = ReaderHttpConfig::komga(
            "user-a",
            "komga-main",
            base_url,
            "komga-key",
            ReaderTransportScope::LoopbackFixture,
        )
        .with_pinned_identity("isbn:redir");
        let transport = ReaderHttpTransport::new(config)?;
        let expectation = ReaderExpectation::Komga {
            library: "lib-1".into(),
            series: "series-1".into(),
            book: "book-1".into(),
            page_count: 10,
            saved_page: 1,
        };
        let target = ReaderTarget::from_expectation(
            "user-a",
            "komga-main",
            None,
            "isbn:redir",
            &expectation,
        );

        let err = transport.readback(&target, &expectation).await.unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)));
        assert_eq!(redirect_hits.lock().unwrap().len(), 1);
        assert_eq!(target_hits.lock().unwrap().len(), 0);
        Ok(())
    }

    #[tokio::test]
    async fn rejects_identity_product_calibre_and_invalid_path_mismatches_before_io() -> Result<()>
    {
        let (base_url, recorded) = spawn_loopback_server(|_| MockResponse::empty(200)).await;
        let config = ReaderHttpConfig::komga(
            "user-a",
            "komga-main",
            base_url,
            "komga-key",
            ReaderTransportScope::LoopbackFixture,
        )
        .with_library_scan_opt_in(true)
        .with_pinned_identity("isbn:pinned");
        let transport = ReaderHttpTransport::new(config)?;

        let valid_exp = ReaderExpectation::Komga {
            library: "lib-1".into(),
            series: "series-1".into(),
            book: "book-1".into(),
            page_count: 10,
            saved_page: 1,
        };

        let wrong_principal =
            ReaderTarget::from_expectation("user-b", "komga-main", None, "isbn:pinned", &valid_exp);
        assert!(matches!(
            transport.readback(&wrong_principal, &valid_exp).await,
            Err(MonarrError::Policy(_))
        ));

        let wrong_identity =
            ReaderTarget::from_expectation("user-a", "komga-main", None, "isbn:other", &valid_exp);
        assert!(matches!(
            transport.refresh(&wrong_identity, &valid_exp).await,
            Err(MonarrError::Policy(_))
        ));

        let calibre_exp = ReaderExpectation::Calibre {
            book_id: 7,
            identifier_key: "isbn".into(),
            identifier_value: "978".into(),
            format: "epub".into(),
        };
        let calibre_target = ReaderTarget::from_expectation(
            "user-a",
            "komga-main",
            None,
            "isbn:pinned",
            &calibre_exp,
        );
        assert!(matches!(
            transport.refresh(&calibre_target, &calibre_exp).await,
            Err(MonarrError::Policy(_))
        ));
        assert!(matches!(
            transport.readback(&calibre_target, &calibre_exp).await,
            Err(MonarrError::Policy(_))
        ));

        for bad_seg in [
            "", "  ", ".", "..", "a/b", "a\\b", "a?x=1", "a#frag", "a\0b",
        ] {
            let bad_exp = ReaderExpectation::Komga {
                library: "lib-1".into(),
                series: "series-1".into(),
                book: bad_seg.into(),
                page_count: 10,
                saved_page: 1,
            };
            let bad_target = ReaderTarget::from_expectation(
                "user-a",
                "komga-main",
                None,
                "isbn:pinned",
                &bad_exp,
            );
            assert!(
                matches!(
                    transport.readback(&bad_target, &bad_exp).await,
                    Err(MonarrError::Policy(_))
                ),
                "expected invalid path segment {bad_seg:?} to be rejected"
            );
        }

        assert_eq!(recorded.lock().unwrap().len(), 0);
        Ok(())
    }

    #[tokio::test]
    async fn encodes_valid_segments_and_rejects_oversized_response_and_redacts_secrets(
    ) -> Result<()> {
        let (base_url, recorded) = spawn_loopback_server(|req| {
            if req.path == "/api/v1/books/book%20one" {
                MockResponse {
                    status_line: "HTTP/1.1 200 OK".into(),
                    headers: vec![("Content-Type".into(), "application/json".into())],
                    body: vec![b'x'; MAX_READER_RESPONSE_BYTES + 128],
                }
            } else {
                MockResponse::empty(404)
            }
        })
        .await;

        let secret = "super-secret-komga-token-999";
        let config = ReaderHttpConfig::komga(
            "user-a",
            "komga-main",
            base_url,
            secret,
            ReaderTransportScope::LoopbackFixture,
        )
        .with_pinned_identity("isbn:1");
        let debug_str = format!("{config:?}");
        assert!(!debug_str.contains(secret));

        let transport = ReaderHttpTransport::new(config)?;
        assert!(!format!("{transport:?}").contains(secret));

        let exp = ReaderExpectation::Komga {
            library: "lib-1".into(),
            series: "series-1".into(),
            book: "book one".into(),
            page_count: 10,
            saved_page: 1,
        };
        let target = ReaderTarget::from_expectation("user-a", "komga-main", None, "isbn:1", &exp);

        let err = transport.readback(&target, &exp).await.unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)));
        assert!(!err.to_string().contains(secret));
        assert_eq!(recorded.lock().unwrap()[0].path, "/api/v1/books/book%20one");
        Ok(())
    }

    #[test]
    fn validates_url_schemes_ssrf_query_userinfo_and_calibre_config() {
        for bad_url in [
            "http://komga.example.com",
            "http://192.168.1.50:25600",
            "https://user:pass@komga.example.com",
            "https://komga.example.com?token=abc",
            "https://komga.example.com#frag",
            "https://169.254.169.254/latest",
            "https://127.0.0.1:25600",
            "ftp://komga.example.com",
        ] {
            let cfg = ReaderHttpConfig::komga(
                "user-a",
                "komga-main",
                bad_url,
                "secret-key",
                ReaderTransportScope::HttpsPublic,
            );
            assert!(
                ReaderHttpTransport::new(cfg).is_err(),
                "expected {bad_url} to be rejected in HttpsPublic scope"
            );
        }

        let loopback_non_local = ReaderHttpConfig::komga(
            "user-a",
            "komga-main",
            "http://example.com:8080",
            "secret-key",
            ReaderTransportScope::LoopbackFixture,
        );
        assert!(ReaderHttpTransport::new(loopback_non_local).is_err());

        let https_public_ok = ReaderHttpConfig::komga(
            "user-a",
            "komga-main",
            "https://komga.example.com",
            "secret-key",
            ReaderTransportScope::HttpsPublic,
        );
        assert!(ReaderHttpTransport::new(https_public_ok).is_ok());
    }

    async fn count_reader_delivery_receipts(db: &Database) -> Result<i64> {
        db.with_conn(|conn| {
            conn.query_row("SELECT COUNT(*) FROM reader_deliveries", [], |r| r.get(0))
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
    }

    #[tokio::test]
    async fn denied_scan_absent_pin_and_contradictory_account_prevent_receipts_and_reads_before_authorized_reopen(
    ) -> Result<()> {
        let (base_url, recorded) =
            spawn_loopback_server(|req| match (req.method.as_str(), req.path.as_str()) {
                ("POST", "/api/v1/libraries/lib-1/scan") => MockResponse::empty(202),
                ("GET", "/api/v1/books/book-guarded") => MockResponse::json(
                    200,
                    &serde_json::json!({
                        "id": "book-guarded",
                        "libraryId": "lib-1",
                        "seriesId": "series-1",
                        "media": { "pagesCount": 80 },
                        "readProgress": { "page": 12, "completed": false }
                    }),
                ),
                _ => MockResponse::empty(404),
            })
            .await;

        let dir = tempfile::tempdir()?;
        let db_path = dir.path().join("guarded_reader.db");
        let db = Database::open(&db_path)?;
        let (media_file_id, revision) =
            seed_committed_media(&db, dir.path(), "komga-guarded", "guarded.cbz").await?;

        let expectation = ReaderExpectation::Komga {
            library: "lib-1".into(),
            series: "series-1".into(),
            book: "book-guarded".into(),
            page_count: 80,
            saved_page: 12,
        };
        let target = ReaderTarget::from_expectation(
            "user-a",
            "komga-main",
            Some("cbz".into()),
            "isbn:guarded",
            &expectation,
        );
        let req = ReaderDeliveryRequest {
            media_file_id,
            revision: Some(revision),
            target,
            expectation,
        };

        let denied_scan = ReaderHttpTransport::new(
            ReaderHttpConfig::komga(
                "user-a",
                "komga-main",
                base_url.as_str(),
                "komga-key",
                ReaderTransportScope::LoopbackFixture,
            )
            .with_pinned_identity("isbn:guarded"),
        )?;
        let err = ReaderDelivery::new(db, denied_scan)
            .deliver(&req)
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)));
        assert_eq!(recorded.lock().unwrap().len(), 0);

        let db = Database::open(&db_path)?;
        assert_eq!(count_reader_delivery_receipts(&db).await?, 0);

        let absent_pin = ReaderHttpTransport::new(
            ReaderHttpConfig::komga(
                "user-a",
                "komga-main",
                base_url.as_str(),
                "komga-key",
                ReaderTransportScope::LoopbackFixture,
            )
            .with_library_scan_opt_in(true),
        )?;
        let err = ReaderDelivery::new(db, absent_pin)
            .deliver(&req)
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)));
        assert_eq!(recorded.lock().unwrap().len(), 0);

        let db = Database::open(&db_path)?;
        assert_eq!(count_reader_delivery_receipts(&db).await?, 0);

        let wrong_account = ReaderHttpTransport::new(
            ReaderHttpConfig::komga(
                "user-b",
                "komga-main",
                base_url.as_str(),
                "komga-key",
                ReaderTransportScope::LoopbackFixture,
            )
            .with_library_scan_opt_in(true)
            .with_pinned_identity("isbn:guarded"),
        )?;
        assert!(matches!(
            wrong_account.readback(&req.target, &req.expectation).await,
            Err(MonarrError::Policy(_))
        ));
        let err = ReaderDelivery::new(db, wrong_account)
            .deliver(&req)
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)));
        assert_eq!(recorded.lock().unwrap().len(), 0);

        let db = Database::open(&db_path)?;
        assert_eq!(count_reader_delivery_receipts(&db).await?, 0);

        let authorized = ReaderHttpTransport::new(
            ReaderHttpConfig::komga(
                "user-a",
                "komga-main",
                base_url,
                "komga-key",
                ReaderTransportScope::LoopbackFixture,
            )
            .with_library_scan_opt_in(true)
            .with_pinned_identity("isbn:guarded"),
        )?;
        assert_eq!(
            ReaderDelivery::new(db, authorized.clone())
                .deliver(&req)
                .await?,
            ReaderDeliveryOutcome::Confirmed
        );
        {
            let reqs = recorded.lock().unwrap();
            assert_eq!(reqs.len(), 2);
            assert_eq!(reqs[0].method, "POST");
            assert_eq!(reqs[0].path, "/api/v1/libraries/lib-1/scan");
            assert_eq!(reqs[1].method, "GET");
            assert_eq!(reqs[1].path, "/api/v1/books/book-guarded");
        }

        let reopened = Database::open(&db_path)?;
        assert_eq!(count_reader_delivery_receipts(&reopened).await?, 1);
        assert_eq!(
            ReaderDelivery::new(reopened, authorized)
                .deliver(&req)
                .await?,
            ReaderDeliveryOutcome::Confirmed
        );
        assert_eq!(recorded.lock().unwrap().len(), 2);
        Ok(())
    }

    #[tokio::test]
    async fn read_only_restart_recovers_unacknowledged_claim_without_second_post_and_denies_stale_identity(
    ) -> Result<()> {
        let (base_url, recorded) =
            spawn_loopback_server(|req| match (req.method.as_str(), req.path.as_str()) {
                ("POST", "/api/v1/libraries/lib-1/scan") => MockResponse::empty(500),
                ("GET", "/api/v1/books/book-ro-recover") => MockResponse::json(
                    200,
                    &serde_json::json!({
                        "id": "book-ro-recover",
                        "libraryId": "lib-1",
                        "seriesId": "series-1",
                        "media": { "pagesCount": 64 },
                        "readProgress": { "page": 16, "completed": false }
                    }),
                ),
                _ => MockResponse::empty(404),
            })
            .await;

        let dir = tempfile::tempdir()?;
        let db_path = dir.path().join("ro_restart.db");
        let db = Database::open(&db_path)?;
        let (media_file_id, revision) =
            seed_committed_media(&db, dir.path(), "komga-ro-recover", "recover.cbz").await?;
        let (fresh_file_id, fresh_revision) =
            seed_committed_media(&db, dir.path(), "komga-ro-fresh", "fresh.cbz").await?;

        let expectation = ReaderExpectation::Komga {
            library: "lib-1".into(),
            series: "series-1".into(),
            book: "book-ro-recover".into(),
            page_count: 64,
            saved_page: 16,
        };
        let req = ReaderDeliveryRequest {
            media_file_id,
            revision: Some(revision),
            target: ReaderTarget::from_expectation(
                "user-a",
                "komga-main",
                Some("cbz".into()),
                "isbn:ro-recover",
                &expectation,
            ),
            expectation,
        };

        let fresh_exp = ReaderExpectation::Komga {
            library: "lib-1".into(),
            series: "series-1".into(),
            book: "book-ro-fresh".into(),
            page_count: 32,
            saved_page: 4,
        };
        let fresh_req = ReaderDeliveryRequest {
            media_file_id: fresh_file_id,
            revision: Some(fresh_revision),
            target: ReaderTarget::from_expectation(
                "user-a",
                "komga-main",
                Some("cbz".into()),
                "isbn:ro-recover",
                &fresh_exp,
            ),
            expectation: fresh_exp,
        };

        // Fresh item is strictly blocked in read-only mode without creating a claim.
        let read_only = ReaderHttpTransport::new(
            ReaderHttpConfig::komga(
                "user-a",
                "komga-main",
                base_url.as_str(),
                "komga-key",
                ReaderTransportScope::LoopbackFixture,
            )
            .with_pinned_identity("isbn:ro-recover"),
        )?;
        assert!(matches!(
            ReaderDelivery::new(db, read_only.clone())
                .deliver(&fresh_req)
                .await,
            Err(MonarrError::Policy(_))
        ));
        assert_eq!(recorded.lock().unwrap().len(), 0);

        let db = Database::open(&db_path)?;
        assert_eq!(count_reader_delivery_receipts(&db).await?, 0);

        // Authorized delivery sends the initial POST and loses the ack (HTTP 500),
        // leaving an unacknowledged 'claimed' receipt in SQLite.
        let authorized = ReaderHttpTransport::new(
            ReaderHttpConfig::komga(
                "user-a",
                "komga-main",
                base_url.as_str(),
                "komga-key",
                ReaderTransportScope::LoopbackFixture,
            )
            .with_library_scan_opt_in(true)
            .with_pinned_identity("isbn:ro-recover"),
        )?;
        assert!(matches!(
            ReaderDelivery::new(db, authorized).deliver(&req).await,
            Err(MonarrError::Network(_))
        ));
        {
            let reqs = recorded.lock().unwrap();
            assert_eq!(reqs.len(), 1);
            assert_eq!(reqs[0].method, "POST");
            assert_eq!(reqs[0].path, "/api/v1/libraries/lib-1/scan");
        }

        // Revoked / stale identity strictly blocks all I/O even with an existing claim.
        let db = Database::open(&db_path)?;
        let absent_pin = ReaderHttpTransport::new(ReaderHttpConfig::komga(
            "user-a",
            "komga-main",
            base_url.as_str(),
            "komga-key",
            ReaderTransportScope::LoopbackFixture,
        ))?;
        assert!(matches!(
            ReaderDelivery::new(db, absent_pin).deliver(&req).await,
            Err(MonarrError::Policy(_))
        ));

        let db = Database::open(&db_path)?;
        let wrong_pin = ReaderHttpTransport::new(
            ReaderHttpConfig::komga(
                "user-a",
                "komga-main",
                base_url.as_str(),
                "komga-key",
                ReaderTransportScope::LoopbackFixture,
            )
            .with_pinned_identity("isbn:stale"),
        )?;
        assert!(matches!(
            ReaderDelivery::new(db, wrong_pin).deliver(&req).await,
            Err(MonarrError::Policy(_))
        ));

        let db = Database::open(&db_path)?;
        let wrong_principal = ReaderHttpTransport::new(
            ReaderHttpConfig::komga(
                "user-b",
                "komga-main",
                base_url.as_str(),
                "komga-key",
                ReaderTransportScope::LoopbackFixture,
            )
            .with_pinned_identity("isbn:ro-recover"),
        )?;
        assert!(matches!(
            ReaderDelivery::new(db, wrong_principal).deliver(&req).await,
            Err(MonarrError::Policy(_))
        ));
        assert_eq!(recorded.lock().unwrap().len(), 1);

        // Same identity with allow_library_scan=false recovers via GET readback only (no second POST).
        let db = Database::open(&db_path)?;
        assert_eq!(
            ReaderDelivery::new(db, read_only.clone())
                .deliver(&req)
                .await?,
            ReaderDeliveryOutcome::Confirmed
        );
        {
            let reqs = recorded.lock().unwrap();
            assert_eq!(reqs.len(), 2);
            assert_eq!(reqs[0].method, "POST");
            assert_eq!(reqs[1].method, "GET");
            assert_eq!(reqs[1].path, "/api/v1/books/book-ro-recover");
        }

        // Confirmed receipt also succeeds in read-only mode with zero additional HTTP calls.
        let db = Database::open(&db_path)?;
        assert_eq!(
            ReaderDelivery::new(db, read_only).deliver(&req).await?,
            ReaderDeliveryOutcome::Confirmed
        );
        assert_eq!(recorded.lock().unwrap().len(), 2);
        Ok(())
    }

    #[tokio::test]
    async fn direct_readback_rejects_absent_or_changed_pinned_identity_before_io() -> Result<()> {
        let (base_url, recorded) = spawn_loopback_server(|_| MockResponse::empty(200)).await;
        let expectation = ReaderExpectation::Komga {
            library: "lib-1".into(),
            series: "series-1".into(),
            book: "book-pin-check".into(),
            page_count: 20,
            saved_page: 5,
        };
        let target = ReaderTarget::from_expectation(
            "user-a",
            "komga-main",
            Some("cbz".into()),
            "isbn:expected",
            &expectation,
        );

        let absent_pin = ReaderHttpTransport::new(ReaderHttpConfig::komga(
            "user-a",
            "komga-main",
            base_url.as_str(),
            "komga-key",
            ReaderTransportScope::LoopbackFixture,
        ))?;
        assert!(matches!(
            absent_pin.authorize_readback(&target, &expectation),
            Err(MonarrError::Policy(_))
        ));
        assert!(matches!(
            absent_pin.readback(&target, &expectation).await,
            Err(MonarrError::Policy(_))
        ));

        let changed_pin = ReaderHttpTransport::new(
            ReaderHttpConfig::komga(
                "user-a",
                "komga-main",
                base_url.as_str(),
                "komga-key",
                ReaderTransportScope::LoopbackFixture,
            )
            .with_pinned_identity("isbn:other"),
        )?;
        assert!(matches!(
            changed_pin.authorize_readback(&target, &expectation),
            Err(MonarrError::Policy(_))
        ));
        assert!(matches!(
            changed_pin.readback(&target, &expectation).await,
            Err(MonarrError::Policy(_))
        ));

        let matching_pin = ReaderHttpTransport::new(
            ReaderHttpConfig::komga(
                "user-a",
                "komga-main",
                base_url,
                "komga-key",
                ReaderTransportScope::LoopbackFixture,
            )
            .with_pinned_identity("isbn:expected"),
        )?;
        let changed_target = ReaderTarget::from_expectation(
            "user-a",
            "komga-main",
            Some("cbz".into()),
            "isbn:changed",
            &expectation,
        );
        assert!(matches!(
            matching_pin.authorize_readback(&changed_target, &expectation),
            Err(MonarrError::Policy(_))
        ));
        assert!(matches!(
            matching_pin.readback(&changed_target, &expectation).await,
            Err(MonarrError::Policy(_))
        ));

        assert_eq!(recorded.lock().unwrap().len(), 0);
        Ok(())
    }

    #[tokio::test]
    async fn audiobookshelf_readback_requests_expanded_item_for_duration() -> Result<()> {
        let (base_url, recorded) =
            spawn_loopback_server(|req| match (req.method.as_str(), req.path.as_str()) {
                ("GET", "/api/items/item-expanded") => MockResponse::json(
                    200,
                    &serde_json::json!({
                        "id": "item-expanded",
                        "libraryId": "lib-audio",
                        "media": {}
                    }),
                ),
                ("GET", "/api/items/item-expanded?expanded=1") => MockResponse::json(
                    200,
                    &serde_json::json!({
                        "id": "item-expanded",
                        "libraryId": "lib-audio",
                        "media": { "duration": 10.0 }
                    }),
                ),
                ("GET", "/api/me/progress/item-expanded") => MockResponse::json(
                    200,
                    &serde_json::json!({
                        "libraryItemId": "item-expanded",
                        "duration": 10.0,
                        "currentTime": 7.5,
                        "isFinished": false
                    }),
                ),
                _ => MockResponse::empty(404),
            })
            .await;

        let config = ReaderHttpConfig::audiobookshelf(
            "user-a",
            "abs-main",
            base_url,
            "abs-secret-token",
            ReaderTransportScope::LoopbackFixture,
        )
        .with_pinned_identity("asin:B239");
        assert!(!config.allow_library_scan);
        let transport = ReaderHttpTransport::new(config)?;

        let expectation = ReaderExpectation::Audiobookshelf {
            library: "lib-audio".into(),
            item: "item-expanded".into(),
            duration_ms: 10_000,
            progress_ms: 7_500,
        };
        let target =
            ReaderTarget::from_expectation("user-a", "abs-main", None, "asin:B239", &expectation);

        let readback = transport.readback(&target, &expectation).await?;
        assert!(expectation.matches_readback(&readback.primary, readback.progress.as_ref()));

        let reqs = recorded.lock().unwrap();
        assert_eq!(reqs.len(), 2);
        assert_eq!(reqs[0].method, "GET");
        assert_eq!(reqs[0].path, "/api/items/item-expanded?expanded=1");
        assert_eq!(reqs[1].method, "GET");
        assert_eq!(reqs[1].path, "/api/me/progress/item-expanded");
        Ok(())
    }

    #[tokio::test]
    async fn audiobookshelf_read_only_and_token_guards_prevent_cleartext_mutation_and_leaks(
    ) -> Result<()> {
        let secret_token = "abs-top-secret-bearer-9911";

        // 1. Cleartext HTTP on non-loopback scopes is rejected before any network call.
        for scope in [
            ReaderTransportScope::HttpsPublic,
            ReaderTransportScope::HttpsPrivateLan,
        ] {
            let err = ReaderHttpTransport::new(
                ReaderHttpConfig::audiobookshelf(
                    "user-a",
                    "abs-lan",
                    "http://192.168.1.42:13378",
                    secret_token,
                    scope,
                )
                .with_pinned_identity("asin:B001"),
            )
            .unwrap_err();
            assert!(matches!(err, MonarrError::Policy(_)));
            assert!(!err.to_string().contains(secret_token));
        }

        // 2. Empty, blank, or CRLF bearer tokens fail config validation with zero leaks.
        for bad_tok in ["", "   ", "tok\r\nX-Injected: 1"] {
            let err = ReaderHttpTransport::new(
                ReaderHttpConfig::audiobookshelf(
                    "user-a",
                    "abs-loop",
                    "http://127.0.0.1:13378",
                    bad_tok,
                    ReaderTransportScope::LoopbackFixture,
                )
                .with_pinned_identity("asin:B001"),
            )
            .unwrap_err();
            assert!(matches!(err, MonarrError::Config(_)));
        }

        // 3. Default config is read-only (`allow_library_scan == false`): refresh is refused
        // with zero outbound traffic, and Debug output never exposes the bearer token.
        let (base_url, recorded) = spawn_loopback_server(|req| {
            if req.path == "/api/items/item-redirect?expanded=1" {
                MockResponse::redirect("https://evil.example/steal-token")
            } else if req.path == "/api/items/item-unauth?expanded=1" {
                MockResponse::empty(401)
            } else {
                MockResponse::empty(404)
            }
        })
        .await;

        let config = ReaderHttpConfig::audiobookshelf(
            "user-a",
            "abs-main",
            base_url,
            secret_token,
            ReaderTransportScope::LoopbackFixture,
        )
        .with_pinned_identity("asin:B001");
        assert!(!config.allow_library_scan);
        let debug_str = format!("{config:?}");
        assert!(!debug_str.contains(secret_token));
        assert!(debug_str.contains("[REDACTED]"));

        let transport = ReaderHttpTransport::new(config)?;
        let expectation = ReaderExpectation::Audiobookshelf {
            library: "lib-audio".into(),
            item: "item-redirect".into(),
            duration_ms: 10_000,
            progress_ms: 5_000,
        };
        let target =
            ReaderTarget::from_expectation("user-a", "abs-main", None, "asin:B001", &expectation);

        assert!(matches!(
            transport.authorize_delivery(&target, &expectation),
            Err(MonarrError::Policy(_))
        ));
        assert!(matches!(
            transport.refresh(&target, &expectation).await,
            Err(MonarrError::Policy(_))
        ));
        assert!(recorded.lock().unwrap().is_empty());

        // 4. Redirects and 401 responses fail closed without leaking the bearer token or
        // issuing any mutating HTTP verb.
        let redirect_err = transport.readback(&target, &expectation).await.unwrap_err();
        assert!(matches!(redirect_err, MonarrError::Policy(_)));
        assert!(!redirect_err.to_string().contains(secret_token));

        let unauth_exp = ReaderExpectation::Audiobookshelf {
            library: "lib-audio".into(),
            item: "item-unauth".into(),
            duration_ms: 10_000,
            progress_ms: 5_000,
        };
        let unauth_target =
            ReaderTarget::from_expectation("user-a", "abs-main", None, "asin:B001", &unauth_exp);
        let unauth_err = transport
            .readback(&unauth_target, &unauth_exp)
            .await
            .unwrap_err();
        assert!(matches!(unauth_err, MonarrError::Network(_)));
        assert!(!unauth_err.to_string().contains(secret_token));

        let reqs = recorded.lock().unwrap();
        assert!(reqs.iter().all(|r| r.method == "GET"));
        Ok(())
    }
}

#[cfg(test)]
mod real_reader_tests;
