use async_trait::async_trait;
use chrono::{DateTime, Utc};
use monarr_core::net::canonicalize_ip;
use monarr_core::{MonarrError, Result, SecretString};
use monarr_db::Database;
use monarr_kernel::{
    read_bounded_json, redact_error, validate_http_url_with_policy, HttpClientPool, IpScopePolicy,
};
use reqwest::header::{HeaderValue, AUTHORIZATION};
use reqwest::{Client, RequestBuilder, StatusCode, Url};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use super::{Edition, Library, ObservedPlayback, Page, Provider, Scope, Snapshot};

const MAX_IDENT_BYTES: usize = 128;
const MAX_PAGE_SIZE: usize = 100;
const MAX_TOTAL_ITEMS: usize = 10_000;
const MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
const REQUEST_DEADLINE: Duration = Duration::from_secs(30);

/// Isolated HTTP adapter for opt-in Jellyfin and Emby library reconciliation.
#[derive(Clone)]
pub struct LibraryClient {
    scope: Scope,
    base_url: Url,
    base_prefix: String,
    token: SecretString,
    allow_refresh: bool,
    include_watch_state: bool,
    verified_server: Arc<AtomicBool>,
    client: Client,
}

impl fmt::Debug for LibraryClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LibraryClient")
            .field("scope", &self.scope)
            .field("allow_refresh", &self.allow_refresh)
            .field("include_watch_state", &self.include_watch_state)
            .finish_non_exhaustive()
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct PublicSystemInfo {
    id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct ItemsResponse {
    items: Vec<ExternalItem>,
    total_record_count: usize,
    #[serde(default)]
    start_index: Option<usize>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct ExternalItem {
    id: String,
    #[serde(default)]
    server_id: Option<String>,
    #[serde(default)]
    media_sources: Vec<ExternalMediaSource>,
    #[serde(default)]
    user_data: Option<serde_json::Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct ExternalMediaSource {
    id: String,
}

/// Declarative sync specification for an external Jellyfin/Emby media server (`P1-18`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalServerSyncSpec {
    pub scope: Scope,
    pub origin: String,
    #[serde(default)]
    pub allow_refresh: bool,
    #[serde(default)]
    pub include_watch_state: bool,
    /// When `true`, allows `http://` strictly for literal loopback, RFC1918, link-local
    /// (excluding `169.254.169.254`), and IPv6 ULA IP addresses. Public IPs and DNS hostnames
    /// always require `https://`.
    #[serde(default)]
    pub allow_insecure_lan_http: bool,
}

impl LibraryClient {
    /// Construct a validated external library client pinned to `scope` and `origin`.
    pub fn new(
        scope: Scope,
        origin: &str,
        token: SecretString,
        allow_refresh: bool,
    ) -> Result<Self> {
        Self::new_with_lan_http_policy(scope, origin, token, allow_refresh, false)
    }

    /// Construct a validated external library client from a declarative [`ExternalServerSyncSpec`].
    pub fn from_sync_spec(spec: &ExternalServerSyncSpec, token: SecretString) -> Result<Self> {
        Ok(Self::new_with_lan_http_policy(
            spec.scope.clone(),
            &spec.origin,
            token,
            spec.allow_refresh,
            spec.allow_insecure_lan_http,
        )?
        .with_watch_state(spec.include_watch_state))
    }

    /// Construct a validated external library client with explicit LAN plain-HTTP opt-in (`P1-18`).
    pub fn new_with_lan_http_policy(
        scope: Scope,
        origin: &str,
        token: SecretString,
        allow_refresh: bool,
        allow_insecure_lan_http: bool,
    ) -> Result<Self> {
        validate_scope(&scope)?;
        validate_token(&token)?;
        let (base_url, base_prefix) = validate_origin_with_policy(origin, allow_insecure_lan_http)?;
        let client = HttpClientPool::try_shared()?.no_redirect_lan_safe().clone();
        Ok(Self {
            scope,
            base_url,
            base_prefix,
            token,
            allow_refresh,
            include_watch_state: false,
            verified_server: Arc::new(AtomicBool::new(false)),
            client,
        })
    }

    /// Opt in to reading `UserData` playback state on library item pages.
    pub fn with_watch_state(mut self, enabled: bool) -> Self {
        self.include_watch_state = enabled;
        self
    }

    /// Scan the pinned external library scope and durably persist a complete snapshot.
    pub async fn scan(&self, db: &Database, scope: &Scope) -> Result<Snapshot> {
        super::scan(db, scope, self).await
    }

    /// Trigger a targeted refresh for `edition` at most once per `(scope, edition, revision)`.
    pub async fn refresh_once(
        &self,
        db: &Database,
        scope: &Scope,
        edition: &Edition,
        revision: &str,
    ) -> Result<bool> {
        super::refresh_once(db, scope, edition, revision, self).await
    }

    fn ensure_matching_scope(&self, scope: &Scope) -> Result<()> {
        if scope != &self.scope {
            return Err(MonarrError::Policy(
                "external library scope does not match pinned client scope".into(),
            ));
        }
        Ok(())
    }

    fn ensure_verified_server(&self) -> Result<()> {
        if !self.verified_server.load(Ordering::SeqCst) {
            return Err(MonarrError::Policy(
                "external server public identity must be verified before authenticated requests"
                    .into(),
            ));
        }
        Ok(())
    }

    fn endpoint_url(&self, path: &str) -> Result<Url> {
        let mut url = self.base_url.clone();
        let full_path = if self.base_prefix.is_empty() {
            path.to_string()
        } else {
            format!("{}{}", self.base_prefix, path)
        };
        url.set_path(&full_path);
        url.set_query(None);
        url.set_fragment(None);
        Ok(url)
    }

    fn page_url(&self, start: usize, limit: usize) -> Result<Url> {
        let path = match self.scope.provider {
            Provider::Jellyfin => "/Items".to_string(),
            Provider::Emby => ["/Users", &self.scope.viewer, "Items"].join("/"),
        };
        let mut url = self.endpoint_url(&path)?;
        {
            let mut pairs = url.query_pairs_mut();
            if self.scope.provider == Provider::Jellyfin {
                pairs.append_pair("UserId", &self.scope.viewer);
            }
            pairs
                .append_pair("ParentId", &self.scope.library)
                .append_pair("StartIndex", &start.to_string())
                .append_pair("Limit", &limit.to_string())
                .append_pair("Recursive", "true")
                .append_pair("Fields", "MediaSources")
                .append_pair("IncludeItemTypes", "Movie,Episode")
                .append_pair("EnableTotalRecordCount", "true");
            if self.include_watch_state {
                pairs.append_pair("EnableUserData", "true");
            }
        }
        Ok(url)
    }

    fn apply_auth(&self, req: RequestBuilder) -> Result<RequestBuilder> {
        match self.scope.provider {
            Provider::Jellyfin => {
                let raw = format!(
                    "MediaBrowser Client=\"Monarr\", Device=\"Monarr\", DeviceId=\"monarr\", Version=\"1\", Token=\"{}\"",
                    self.token.expose_secret()
                );
                let val = HeaderValue::from_str(&raw).map_err(|_| {
                    MonarrError::Config("invalid external Jellyfin authorization token".into())
                })?;
                Ok(req.header(AUTHORIZATION, val))
            }
            Provider::Emby => {
                let val = HeaderValue::from_str(self.token.expose_secret()).map_err(|_| {
                    MonarrError::Config("invalid external Emby token header".into())
                })?;
                Ok(req.header("X-Emby-Token", val))
            }
        }
    }
}

#[async_trait]
impl Library for LibraryClient {
    async fn identify(&self, scope: &Scope) -> Result<String> {
        self.ensure_matching_scope(scope)?;
        let url = self.endpoint_url("/System/Info/Public")?;
        // Never send credentials to the unauthenticated public info endpoint.
        let req = self.client.get(url);
        let resp = tokio::time::timeout(REQUEST_DEADLINE, req.send())
            .await
            .map_err(|_| MonarrError::Network("external public info request timed out".into()))?
            .map_err(|e| MonarrError::Network(redact_error(&e)))?;

        if !resp.status().is_success() {
            return Err(MonarrError::Network(format!(
                "external public info request failed with status {}",
                resp.status().as_u16()
            )));
        }

        let info: PublicSystemInfo = tokio::time::timeout(
            REQUEST_DEADLINE,
            read_bounded_json(resp, MAX_RESPONSE_BYTES),
        )
        .await
        .map_err(|_| MonarrError::Network("external public info body read timed out".into()))??;

        let server_id = validate_ident(&info.id, "public server id")?;
        if server_id != self.scope.server {
            self.verified_server.store(false, Ordering::SeqCst);
            return Err(MonarrError::Policy(
                "external server public Id does not match pinned scope".into(),
            ));
        }
        self.verified_server.store(true, Ordering::SeqCst);
        Ok(server_id.to_string())
    }

    async fn page(&self, scope: &Scope, start: usize, limit: usize) -> Result<Page> {
        self.ensure_matching_scope(scope)?;
        self.ensure_verified_server()?;
        if limit == 0 || limit > MAX_PAGE_SIZE {
            return Err(MonarrError::Policy(format!(
                "external page limit must be in 1..={MAX_PAGE_SIZE}"
            )));
        }
        if start > MAX_TOTAL_ITEMS {
            return Err(MonarrError::Policy(format!(
                "external page start exceeds {MAX_TOTAL_ITEMS}"
            )));
        }

        let url = self.page_url(start, limit)?;

        let req = self.apply_auth(self.client.get(url))?;
        let resp = tokio::time::timeout(REQUEST_DEADLINE, req.send())
            .await
            .map_err(|_| MonarrError::Network("external items request timed out".into()))?
            .map_err(|e| MonarrError::Network(redact_error(&e)))?;

        if !resp.status().is_success() {
            return Err(MonarrError::Network(format!(
                "external items request failed with status {}",
                resp.status().as_u16()
            )));
        }

        let payload: ItemsResponse = tokio::time::timeout(
            REQUEST_DEADLINE,
            read_bounded_json(resp, MAX_RESPONSE_BYTES),
        )
        .await
        .map_err(|_| MonarrError::Network("external items body read timed out".into()))??;

        if payload.total_record_count > MAX_TOTAL_ITEMS {
            return Err(MonarrError::Policy(format!(
                "external total record count {} exceeds cap {MAX_TOTAL_ITEMS}",
                payload.total_record_count
            )));
        }
        if payload.items.len() > limit {
            return Err(MonarrError::Policy(
                "external items page exceeded requested limit".into(),
            ));
        }
        if let Some(returned_start) = payload.start_index {
            if returned_start != start {
                return Err(MonarrError::Policy(
                    "external items page StartIndex mismatch".into(),
                ));
            }
        }

        let record_count = payload.items.len();
        let mut items = Vec::with_capacity(record_count);
        let mut observed = if self.include_watch_state {
            Vec::with_capacity(record_count)
        } else {
            Vec::new()
        };
        const MAX_SOURCES_PER_ITEM: usize = 32;
        for raw_item in payload.items {
            let item_id = validate_ident(&raw_item.id, "item id")?;
            if let Some(ref sid) = raw_item.server_id {
                let server_id = validate_ident(sid, "item server id")?;
                if server_id != self.scope.server {
                    self.verified_server.store(false, Ordering::SeqCst);
                    return Err(MonarrError::Policy(
                        "external item ServerId does not match pinned scope".into(),
                    ));
                }
            }
            if raw_item.media_sources.is_empty() {
                return Err(MonarrError::Policy(format!(
                    "external item {item_id} has 0 media sources; expected at least 1"
                )));
            }
            if raw_item.media_sources.len() > MAX_SOURCES_PER_ITEM {
                return Err(MonarrError::Policy(format!(
                    "external item {item_id} has {} media sources; exceeds cap {MAX_SOURCES_PER_ITEM}",
                    raw_item.media_sources.len()
                )));
            }
            let mut seen_src =
                std::collections::HashSet::with_capacity(raw_item.media_sources.len());
            for raw_src in &raw_item.media_sources {
                let source_id = validate_ident(&raw_src.id, "media source id")?;
                if !seen_src.insert(source_id) {
                    continue;
                }
                let edition = Edition {
                    item: item_id.to_string(),
                    source: source_id.to_string(),
                };
                if self.include_watch_state {
                    if let Some(obs) =
                        parse_user_data(&edition, raw_item.user_data.as_ref(), &self.scope.viewer)?
                    {
                        observed.push(obs);
                    }
                }
                items.push(edition);
            }
        }

        Ok(Page {
            start,
            total: payload.total_record_count,
            items,
            observed,
            record_count: Some(record_count),
        })
    }

    async fn refresh(&self, scope: &Scope, edition: &Edition) -> Result<()> {
        if !self.allow_refresh {
            return Err(MonarrError::Policy(
                "external library refresh is disabled for this client".into(),
            ));
        }
        self.ensure_matching_scope(scope)?;
        self.ensure_verified_server()?;
        let item_id = validate_ident(&edition.item, "edition item")?;
        let _source_id = validate_ident(&edition.source, "edition source")?;

        let url = self.endpoint_url(&format!("/Items/{item_id}/Refresh"))?;
        let req = self.apply_auth(self.client.post(url))?;
        let resp = tokio::time::timeout(REQUEST_DEADLINE, req.send())
            .await
            .map_err(|_| MonarrError::Network("external refresh request timed out".into()))?
            .map_err(|e| MonarrError::Network(redact_error(&e)))?;

        match resp.status() {
            StatusCode::OK | StatusCode::ACCEPTED | StatusCode::NO_CONTENT => Ok(()),
            status => Err(MonarrError::Network(format!(
                "external refresh request failed with status {}",
                status.as_u16()
            ))),
        }
    }

    fn allows_refresh(&self) -> bool {
        self.allow_refresh
    }
}

fn validate_scope(scope: &Scope) -> Result<()> {
    validate_ident(&scope.server, "server")?;
    validate_ident(&scope.library, "library")?;
    validate_ident(&scope.viewer, "viewer")?;
    Ok(())
}

fn validate_ident<'a>(raw: &'a str, field: &str) -> Result<&'a str> {
    if raw.is_empty() || raw.len() > MAX_IDENT_BYTES {
        return Err(MonarrError::Config(format!(
            "invalid external {field}: must be 1..={MAX_IDENT_BYTES} bytes"
        )));
    }
    if raw == "." || raw == ".." || raw.contains("..") {
        return Err(MonarrError::Config(format!(
            "invalid external {field}: dot segments are not allowed"
        )));
    }
    if !raw
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    {
        return Err(MonarrError::Config(format!(
            "invalid external {field}: contains disallowed characters"
        )));
    }
    Ok(raw)
}

fn validate_token(token: &SecretString) -> Result<()> {
    let raw = token.expose_secret();
    if raw.trim().is_empty() {
        return Err(MonarrError::Config(
            "external media server token must not be empty".into(),
        ));
    }
    if raw
        .chars()
        .any(|c| c.is_control() || matches!(c, '"' | '\r' | '\n' | '\0'))
    {
        return Err(MonarrError::Config(
            "external media server token contains disallowed characters".into(),
        ));
    }
    Ok(())
}

fn is_lan_http_eligible_ip(ip: IpAddr) -> bool {
    match canonicalize_ip(ip) {
        IpAddr::V4(v4) => v4.is_private(),
        IpAddr::V6(v6) => {
            let seg0 = v6.segments()[0];
            (seg0 & 0xfe00) == 0xfc00
        }
    }
}

fn validate_origin_with_policy(
    origin: &str,
    allow_insecure_lan_http: bool,
) -> Result<(Url, String)> {
    let trimmed = origin.trim();
    if trimmed.is_empty() || trimmed.contains(['\\', '\0', '\r', '\n']) {
        return Err(MonarrError::Policy(
            "invalid external media server origin".into(),
        ));
    }

    // Inspect raw path segments before `Url::parse` normalizes dot segments.
    if let Some((_, after_scheme)) = trimmed.split_once("://") {
        let raw_path_and_rest = after_scheme
            .find('/')
            .map(|idx| &after_scheme[idx..])
            .unwrap_or("");
        let raw_path = raw_path_and_rest.split(['?', '#']).next().unwrap_or("");
        let lower_path = raw_path.to_ascii_lowercase();
        if lower_path.contains("%2e")
            || lower_path.contains("%2f")
            || lower_path.contains("%5c")
            || lower_path.contains("%00")
            || lower_path.contains(';')
        {
            return Err(MonarrError::Policy(
                "unsafe path encoding in external media server origin".into(),
            ));
        }
        for seg in raw_path.split('/') {
            if seg == "." || seg == ".." {
                return Err(MonarrError::Policy(
                    "path traversal segments are not allowed in external origin".into(),
                ));
            }
        }
    }

    let parsed =
        validate_http_url_with_policy(trimmed, IpScopePolicy::AllowPrivateButBlockMetadata)?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(MonarrError::Policy(
            "external media server origin must not contain userinfo".into(),
        ));
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err(MonarrError::Policy(
            "external media server origin must not contain query or fragment".into(),
        ));
    }

    let host = parsed
        .host_str()
        .ok_or_else(|| MonarrError::Policy("external media server origin missing host".into()))?;
    let clean_host = host.trim_matches(['[', ']']);
    let parsed_ip = clean_host.parse::<IpAddr>().ok().map(canonicalize_ip);
    let is_literal_loopback = parsed_ip.is_some_and(|ip| ip.is_loopback());
    let is_literal_private_lan = parsed_ip.is_some_and(is_lan_http_eligible_ip);

    if parsed.scheme() != "https" {
        let allowed_plain_http =
            is_literal_loopback || (allow_insecure_lan_http && is_literal_private_lan);
        if !allowed_plain_http {
            return Err(MonarrError::Policy(
                "external media server origin requires https (or explicit allow_insecure_lan_http on a literal RFC1918/ULA/link-local LAN IP)".into(),
            ));
        }
    }

    let prefix = parsed.path().trim_end_matches('/').to_string();
    if !prefix.is_empty() {
        for seg in prefix.trim_start_matches('/').split('/') {
            if seg.is_empty() || seg == "." || seg == ".." {
                return Err(MonarrError::Policy(
                    "external media server origin contains unsafe path segment".into(),
                ));
            }
        }
    }

    Ok((parsed, prefix))
}

fn canonical_uuid_hex(raw: &str) -> Option<[u8; 32]> {
    let bytes = raw.as_bytes();
    let mut out = [0u8; 32];
    match bytes.len() {
        32 => {
            for (i, &b) in bytes.iter().enumerate() {
                if !b.is_ascii_hexdigit() {
                    return None;
                }
                out[i] = b.to_ascii_lowercase();
            }
            Some(out)
        }
        36 => {
            let mut idx = 0usize;
            for (pos, &b) in bytes.iter().enumerate() {
                if matches!(pos, 8 | 13 | 18 | 23) {
                    if b != b'-' {
                        return None;
                    }
                } else {
                    if !b.is_ascii_hexdigit() {
                        return None;
                    }
                    out[idx] = b.to_ascii_lowercase();
                    idx += 1;
                }
            }
            Some(out)
        }
        _ => None,
    }
}

fn user_id_matches_viewer(user_id: &str, viewer: &str) -> bool {
    if user_id == viewer {
        return true;
    }
    match (canonical_uuid_hex(user_id), canonical_uuid_hex(viewer)) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

fn parse_user_data(
    edition: &Edition,
    raw: Option<&serde_json::Value>,
    pinned_viewer: &str,
) -> Result<Option<ObservedPlayback>> {
    let Some(val) = raw else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    let obj = val
        .as_object()
        .ok_or_else(|| MonarrError::Parse("external item UserData must be a JSON object".into()))?;

    if let Some(uid_val) = obj.get("UserId") {
        if !uid_val.is_null() {
            let uid = uid_val.as_str().ok_or_else(|| {
                MonarrError::Parse("external item UserData.UserId must be a string".into())
            })?;
            if !user_id_matches_viewer(uid, pinned_viewer) {
                return Err(MonarrError::Policy(
                    "external item UserData.UserId does not match pinned viewer".into(),
                ));
            }
        }
    }

    let played = match obj.get("Played") {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::Bool(b)) => Some(*b),
        Some(_) => {
            return Err(MonarrError::Parse(
                "external item UserData.Played must be a boolean".into(),
            ));
        }
    };

    let play_count = match obj.get("PlayCount") {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::Number(n)) => {
            let count = n
                .as_u64()
                .and_then(|v| u32::try_from(v).ok())
                .ok_or_else(|| {
                    MonarrError::Parse(
                        "external item UserData.PlayCount must be a non-negative 32-bit integer"
                            .into(),
                    )
                })?;
            Some(count)
        }
        Some(_) => {
            return Err(MonarrError::Parse(
                "external item UserData.PlayCount must be a non-negative 32-bit integer".into(),
            ));
        }
    };

    let position_ticks = match obj.get("PlaybackPositionTicks") {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::Number(n)) => {
            let ticks = n.as_u64().ok_or_else(|| {
                MonarrError::Parse(
                    "external item UserData.PlaybackPositionTicks must be a non-negative 64-bit integer"
                        .into(),
                )
            })?;
            Some(ticks)
        }
        Some(_) => {
            return Err(MonarrError::Parse(
                "external item UserData.PlaybackPositionTicks must be a non-negative 64-bit integer"
                    .into(),
            ));
        }
    };

    let last_played_at = match obj.get("LastPlayedDate") {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(s)) => {
            let dt = DateTime::parse_from_rfc3339(s).map_err(|_| {
                MonarrError::Parse(
                    "external item UserData.LastPlayedDate must be a valid RFC3339 timestamp"
                        .into(),
                )
            })?;
            Some(dt.with_timezone(&Utc))
        }
        Some(_) => {
            return Err(MonarrError::Parse(
                "external item UserData.LastPlayedDate must be a valid RFC3339 timestamp".into(),
            ));
        }
    };

    if played.is_none()
        && play_count.is_none()
        && position_ticks.is_none()
        && last_played_at.is_none()
    {
        return Ok(None);
    }

    Ok(Some(ObservedPlayback {
        edition: edition.clone(),
        played,
        play_count,
        position_ticks,
        last_played_at,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_scope(provider: Provider) -> Scope {
        Scope {
            provider,
            server: "srv-1".to_string(),
            library: "lib-1".to_string(),
            viewer: "usr-1".to_string(),
        }
    }

    #[test]
    fn origin_validation_enforces_tls_and_safe_paths() {
        assert!(LibraryClient::new(
            sample_scope(Provider::Jellyfin),
            "http://127.0.0.1:8096",
            SecretString::new("tok-1"),
            false,
        )
        .is_ok());

        let emby = LibraryClient::new(
            sample_scope(Provider::Emby),
            "http://[::1]:8096/emby/",
            SecretString::new("tok-1"),
            false,
        )
        .expect("loopback ipv6 emby prefix");
        assert_eq!(emby.base_prefix, "/emby");

        assert!(LibraryClient::new(
            sample_scope(Provider::Jellyfin),
            "http://localhost:8096",
            SecretString::new("tok-1"),
            false,
        )
        .is_err());

        assert!(LibraryClient::new(
            sample_scope(Provider::Jellyfin),
            "http://192.168.1.20:8096",
            SecretString::new("tok-1"),
            false,
        )
        .is_err());

        assert!(LibraryClient::new(
            sample_scope(Provider::Jellyfin),
            "https://user:pass@media.example.com",
            SecretString::new("tok-1"),
            false,
        )
        .is_err());

        assert!(LibraryClient::new(
            sample_scope(Provider::Jellyfin),
            "https://media.example.com?foo=bar",
            SecretString::new("tok-1"),
            false,
        )
        .is_err());

        assert!(LibraryClient::new(
            sample_scope(Provider::Jellyfin),
            "https://media.example.com/emby/../admin",
            SecretString::new("tok-1"),
            false,
        )
        .is_err());
    }

    #[test]
    fn scope_and_token_validation_sanitizes_errors() {
        let mut bad_scope = sample_scope(Provider::Jellyfin);
        bad_scope.viewer = "../admin".to_string();
        assert!(LibraryClient::new(
            bad_scope,
            "https://media.example.com",
            SecretString::new("tok-1"),
            false,
        )
        .is_err());

        let err = LibraryClient::new(
            sample_scope(Provider::Jellyfin),
            "https://media.example.com",
            SecretString::new("bad\"secret\ntoken"),
            false,
        )
        .expect_err("invalid token must fail");
        let msg = err.to_string();
        assert!(!msg.contains("secret"));
    }

    struct SeededFakeLibrary {
        edition: Edition,
        refresh_calls: std::sync::atomic::AtomicUsize,
    }

    #[async_trait]
    impl Library for SeededFakeLibrary {
        async fn identify(&self, scope: &Scope) -> Result<String> {
            Ok(scope.server.clone())
        }

        async fn page(&self, _scope: &Scope, start: usize, _limit: usize) -> Result<Page> {
            Ok(Page {
                start,
                total: 1,
                items: vec![self.edition.clone()],
                observed: Vec::new(),
                record_count: None,
            })
        }

        async fn refresh(&self, _scope: &Scope, _edition: &Edition) -> Result<()> {
            self.refresh_calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    #[tokio::test]
    async fn readonly_refresh_denies_without_network_or_poisoning_durable_key() {
        let scope = sample_scope(Provider::Jellyfin);
        let edition = Edition {
            item: "item-1".to_string(),
            source: "src-1".to_string(),
        };
        let db = Database::open_in_memory().unwrap();
        let fake = SeededFakeLibrary {
            edition: edition.clone(),
            refresh_calls: std::sync::atomic::AtomicUsize::new(0),
        };
        super::super::scan(&db, &scope, &fake).await.unwrap();

        let unopted = LibraryClient::new(
            scope.clone(),
            "http://127.0.0.1:1",
            SecretString::new("tok-1"),
            false,
        )
        .unwrap();
        assert!(!unopted.allows_refresh());

        // Must deny immediately without touching network or claiming the durable receipt key.
        let denied = super::super::refresh_once(&db, &scope, &edition, "rev-1", &unopted).await;
        assert!(matches!(denied, Err(MonarrError::Policy(_))));

        // Subsequent opted-in refresh for the same revision still succeeds and delivers once.
        let delivered = super::super::refresh_once(&db, &scope, &edition, "rev-1", &fake)
            .await
            .unwrap();
        assert!(delivered);
        assert_eq!(fake.refresh_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn unverified_client_rejects_authenticated_page_and_refresh() {
        let scope = sample_scope(Provider::Emby);
        let edition = Edition {
            item: "item-1".to_string(),
            source: "src-1".to_string(),
        };
        let client = LibraryClient::new(
            scope.clone(),
            "http://127.0.0.1:1",
            SecretString::new("tok-1"),
            true,
        )
        .unwrap();
        assert!(client.allows_refresh());

        let page_err = client.page(&scope, 0, 10).await;
        assert!(matches!(page_err, Err(MonarrError::Policy(_))));

        let refresh_err = client.refresh(&scope, &edition).await;
        assert!(matches!(refresh_err, Err(MonarrError::Policy(_))));
    }

    #[test]
    fn watch_state_builder_defaults_disabled_and_keeps_query_intact() {
        let jf_scope = sample_scope(Provider::Jellyfin);
        let client = LibraryClient::new(
            jf_scope,
            "https://media.example.com",
            SecretString::new("tok-1"),
            false,
        )
        .unwrap();
        assert!(!client.include_watch_state);
        assert!(!client.allows_refresh());

        let default_url = client.page_url(0, 25).unwrap();
        assert_eq!(default_url.path(), "/Items");
        let default_pairs: Vec<(String, String)> = default_url
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        assert!(!default_pairs.iter().any(|(k, _)| k == "EnableUserData"));
        assert!(default_pairs.contains(&("Fields".to_string(), "MediaSources".to_string())));
        assert!(default_pairs.contains(&("UserId".to_string(), "usr-1".to_string())));

        let opted = client.with_watch_state(true);
        assert!(opted.include_watch_state);
        assert!(!opted.allows_refresh());
        let opt_url = opted.page_url(0, 25).unwrap();
        let opt_pairs: Vec<(String, String)> = opt_url
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        assert!(opt_pairs.contains(&("EnableUserData".to_string(), "true".to_string())));
        assert!(opt_pairs.contains(&("Fields".to_string(), "MediaSources".to_string())));
        assert!(opt_pairs.contains(&("ParentId".to_string(), "lib-1".to_string())));

        let emby_client = LibraryClient::new(
            sample_scope(Provider::Emby),
            "https://media.example.com/emby",
            SecretString::new("tok-1"),
            true,
        )
        .unwrap()
        .with_watch_state(true);
        assert!(emby_client.allows_refresh());
        let emby_url = emby_client.page_url(10, 50).unwrap();
        assert_eq!(emby_url.path(), ["/emby/Users", "usr-1", "Items"].join("/"));
        assert!(emby_url
            .query_pairs()
            .any(|(k, v)| k == "EnableUserData" && v == "true"));
    }

    #[test]
    fn items_response_deserialization_ignores_malformed_user_data_when_disabled() {
        let raw = serde_json::json!({
            "Items": [
                {
                    "Id": "item-1",
                    "MediaSources": [{ "Id": "src-1" }],
                    "UserData": "malformed-string"
                },
                {
                    "Id": "item-2",
                    "MediaSources": [{ "Id": "src-2" }],
                    "UserData": {
                        "PlayCount": -5,
                        "LastPlayedDate": "not-a-date"
                    }
                }
            ],
            "TotalRecordCount": 2,
            "StartIndex": 0
        });
        let parsed: ItemsResponse = serde_json::from_value(raw).unwrap();
        assert_eq!(parsed.items.len(), 2);
    }

    #[test]
    fn parse_user_data_validates_fields_and_canonical_uuid() {
        let edition = Edition {
            item: "item-1".to_string(),
            source: "src-1".to_string(),
        };
        let viewer_uuid = "01234567-89ab-cdef-0123-456789abcdef";

        assert_eq!(parse_user_data(&edition, None, viewer_uuid).unwrap(), None);
        assert_eq!(
            parse_user_data(&edition, Some(&serde_json::Value::Null), viewer_uuid).unwrap(),
            None
        );

        let valid = serde_json::json!({
            "UserId": "0123456789ABCDEF0123456789ABCDEF",
            "Played": true,
            "PlayCount": 3,
            "PlaybackPositionTicks": 1200000000u64,
            "LastPlayedDate": "2026-01-15T12:30:00Z",
            "IsFavorite": true,
            "Key": "extra-ignored"
        });
        let obs = parse_user_data(&edition, Some(&valid), viewer_uuid)
            .unwrap()
            .expect("expected observation");
        assert_eq!(obs.edition, edition);
        assert_eq!(obs.played, Some(true));
        assert_eq!(obs.play_count, Some(3));
        assert_eq!(obs.position_ticks, Some(1_200_000_000));
        assert!(obs.last_played_at.is_some());

        let unknown_played = serde_json::json!({ "PlayCount": 1 });
        let obs_unknown = parse_user_data(&edition, Some(&unknown_played), viewer_uuid)
            .unwrap()
            .expect("expected observation");
        assert_eq!(obs_unknown.played, None);
        assert_eq!(obs_unknown.play_count, Some(1));

        let bad_cases = vec![
            serde_json::json!("not-an-object"),
            serde_json::json!({ "UserId": 123 }),
            serde_json::json!({ "UserId": "ffffffffffffffffffffffffffffffff" }),
            serde_json::json!({ "Played": "yes" }),
            serde_json::json!({ "PlayCount": -1 }),
            serde_json::json!({ "PlaybackPositionTicks": -5 }),
            serde_json::json!({ "LastPlayedDate": "not-a-timestamp" }),
        ];
        for bad in bad_cases {
            let err = parse_user_data(&edition, Some(&bad), viewer_uuid)
                .expect_err("invalid UserData must fail");
            let msg = err.to_string();
            assert!(!msg.contains("ffffffff"));
            assert!(!msg.contains("not-a-timestamp"));
            assert!(!msg.contains(viewer_uuid));
        }
    }

    #[test]
    fn p1_18_allow_insecure_lan_http_permits_private_ip_only_when_opted_in_and_blocks_public_hosts()
    {
        let base_spec = ExternalServerSyncSpec {
            scope: sample_scope(Provider::Jellyfin),
            origin: "http://192.168.1.20:8096".into(),
            allow_refresh: false,
            include_watch_state: false,
            allow_insecure_lan_http: false,
        };
        assert!(LibraryClient::from_sync_spec(&base_spec, SecretString::new("tok-1")).is_err());

        let lan_spec = ExternalServerSyncSpec {
            allow_insecure_lan_http: true,
            ..base_spec.clone()
        };
        assert!(LibraryClient::from_sync_spec(&lan_spec, SecretString::new("tok-1")).is_ok());

        for lan_origin in [
            "http://10.0.0.5:8096",
            "http://172.16.4.10:8096",
            "http://[fd00::12]:8096",
        ] {
            let spec = ExternalServerSyncSpec {
                origin: lan_origin.into(),
                ..lan_spec.clone()
            };
            assert!(
                LibraryClient::from_sync_spec(&spec, SecretString::new("tok-1")).is_ok(),
                "expected LAN IP {lan_origin} to be accepted with allow_insecure_lan_http=true"
            );
        }

        for rejected_origin in [
            "http://example.com:8096",
            "http://93.184.216.34:8096",
            "http://169.254.169.254:80",
            "http://169.254.10.20:8096",
            "http://jellyfin.local:8096",
        ] {
            let spec = ExternalServerSyncSpec {
                origin: rejected_origin.into(),
                ..lan_spec.clone()
            };
            assert!(
                LibraryClient::from_sync_spec(&spec, SecretString::new("tok-1")).is_err(),
                "expected {rejected_origin} to be rejected even with allow_insecure_lan_http=true"
            );
        }
    }
}
