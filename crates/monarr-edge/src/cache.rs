use bytes::Bytes;
use http::{header, HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use monarr_core::EdgeCacheConfig;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::Notify;

const MIN_ENTRY_ACCOUNTING_BYTES: usize = 64;
const PLAIN_CACHE_BUCKET: &str = "__plain__";

#[derive(Debug, Clone)]
pub struct CachedResponse {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Bytes,
    pub inserted_at: Instant,
    pub expires_at: Instant,
    size_bytes: usize,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct CacheStats {
    pub enabled: bool,
    pub entries: usize,
    pub max_entries: usize,
    pub current_bytes: usize,
    pub max_bytes: usize,
    pub hits: u64,
    pub misses: u64,
    pub bypasses: u64,
    pub evictions: u64,
}

struct CacheEntry {
    response: Arc<CachedResponse>,
    generation: u64,
}

struct LruState {
    entries: HashMap<String, CacheEntry>,
    order: VecDeque<(u64, String)>,
    next_gen: u64,
    current_bytes: usize,
}

impl LruState {
    fn next_generation(&mut self) -> u64 {
        self.next_gen = self.next_gen.wrapping_add(1);
        self.next_gen
    }

    fn compact_if_needed(&mut self) {
        let threshold = self.entries.len().saturating_mul(4).max(256);
        if self.order.len() > threshold {
            let entries = &self.entries;
            self.order
                .retain(|(gen, k)| entries.get(k).is_some_and(|e| e.generation == *gen));
        }
    }
}

/// RAII singleflight leader guard. Dropping the guard always removes the in-flight key
/// and wakes all waiting followers so panics, cancellations, or errors can never deadlock.
pub struct InflightGuard {
    key: String,
    notify: Arc<Notify>,
    inflight: Arc<Mutex<HashMap<String, Arc<Notify>>>>,
}

impl Drop for InflightGuard {
    fn drop(&mut self) {
        {
            let mut map = self.inflight.lock().unwrap_or_else(|e| e.into_inner());
            if map
                .get(&self.key)
                .is_some_and(|existing| Arc::ptr_eq(existing, &self.notify))
            {
                map.remove(&self.key);
            }
        }
        self.notify.notify_waiters();
    }
}

/// Outcome of acquiring a singleflight slot for a cache-miss key.
pub enum InflightAcquire {
    /// Caller is the leader responsible for fetching upstream and populating the cache.
    Leader(InflightGuard),
    /// Another request is already fetching this key; wait on the notifier and re-check the cache.
    Wait(Arc<Notify>),
}

/// Bounded byte- and entry-capped LRU cache strictly restricted to safe, public, immutable edge responses.
pub struct EdgeCache {
    enabled: bool,
    max_bytes: usize,
    max_entry_bytes: usize,
    max_entries: usize,
    default_ttl: Duration,
    max_ttl: Duration,
    cache_hls_segments: bool,
    state: Mutex<LruState>,
    inflight: Arc<Mutex<HashMap<String, Arc<Notify>>>>,
    hits: AtomicU64,
    misses: AtomicU64,
    bypasses: AtomicU64,
    evictions: AtomicU64,
    current_bytes_atomic: AtomicUsize,
    entries_atomic: AtomicUsize,
}

impl EdgeCache {
    pub fn new(cfg: &EdgeCacheConfig) -> Self {
        Self {
            enabled: cfg.enabled
                && cfg.max_bytes > 0
                && cfg.max_entry_bytes > 0
                && cfg.max_entries > 0,
            max_bytes: cfg.max_bytes,
            max_entry_bytes: cfg.max_entry_bytes,
            max_entries: cfg.max_entries,
            default_ttl: Duration::from_secs(cfg.default_ttl_secs),
            max_ttl: Duration::from_secs(cfg.max_ttl_secs.max(1)),
            cache_hls_segments: cfg.cache_hls_segments,
            state: Mutex::new(LruState {
                entries: HashMap::new(),
                order: VecDeque::new(),
                next_gen: 0,
                current_bytes: 0,
            }),
            inflight: Arc::new(Mutex::new(HashMap::new())),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            bypasses: AtomicU64::new(0),
            evictions: AtomicU64::new(0),
            current_bytes_atomic: AtomicUsize::new(0),
            entries_atomic: AtomicUsize::new(0),
        }
    }

    /// Acquire singleflight leadership for `key` on a cache miss, or receive a `Notify` handle
    /// to wait for the current in-flight leader to complete.
    pub fn acquire_inflight(&self, key: &str) -> InflightAcquire {
        let mut map = self.inflight.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = map.get(key) {
            return InflightAcquire::Wait(Arc::clone(existing));
        }
        let notify = Arc::new(Notify::new());
        map.insert(key.to_owned(), Arc::clone(&notify));
        InflightAcquire::Leader(InflightGuard {
            key: key.to_owned(),
            notify,
            inflight: Arc::clone(&self.inflight),
        })
    }

    /// Wait for an in-flight leader to finish without missed-wakeup races, bounded by `timeout`.
    pub async fn wait_inflight(&self, key: &str, notify: Arc<Notify>, timeout: Duration) {
        let notified = notify.notified();
        tokio::pin!(notified);
        // Register waiter BEFORE checking whether the leader already finished.
        notified.as_mut().enable();
        let still_inflight = {
            let map = self.inflight.lock().unwrap_or_else(|e| e.into_inner());
            map.get(key)
                .is_some_and(|existing| Arc::ptr_eq(existing, &notify))
        };
        if !still_inflight {
            return;
        }
        let _ = tokio::time::timeout(timeout, notified).await;
    }

    pub fn max_entry_bytes(&self) -> usize {
        self.max_entry_bytes
    }

    pub fn cache_hls_segments(&self) -> bool {
        self.cache_hls_segments
    }

    /// Return `true` if this request is eligible for cache lookup/storage at all.
    ///
    /// Expects `path` to already be canonicalized via `canonicalize_request_path`.
    pub fn is_request_cacheable(
        &self,
        method: &Method,
        path: &str,
        query: Option<&str>,
        headers: &HeaderMap,
        is_primary: bool,
    ) -> bool {
        if !self.enabled || !is_primary {
            return false;
        }
        if method != Method::GET && method != Method::HEAD {
            return false;
        }
        // Never cache authenticated, personalized, or byte-range requests.
        if headers.contains_key(header::AUTHORIZATION)
            || headers.contains_key(header::COOKIE)
            || headers.contains_key(header::RANGE)
            || headers.contains_key("x-api-key")
            || headers.contains_key("x-emby-token")
            || headers.contains_key("x-emby-authorization")
            || headers.contains_key("x-mediabrowser-token")
            || headers.contains_key("x-plex-token")
        {
            return false;
        }
        // Honor client cache bypass directives.
        for val in headers.get_all(header::CACHE_CONTROL) {
            let Ok(s) = val.to_str() else {
                return false;
            };
            for directive in s.split(',') {
                let name = directive
                    .split('=')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase();
                if name == "no-cache" || name == "no-store" {
                    return false;
                }
            }
        }
        for val in headers.get_all(header::PRAGMA) {
            let Ok(s) = val.to_str() else {
                return false;
            };
            if s.split(',')
                .any(|part| part.trim().eq_ignore_ascii_case("no-cache"))
            {
                return false;
            }
        }
        // Never cache requests carrying sensitive query parameters.
        if let Some(q) = query {
            if has_sensitive_query_param(q) {
                return false;
            }
        }
        // Never cache playlists or API/MCP/WebSocket/streaming control routes.
        let low = path.to_ascii_lowercase();
        if low.ends_with(".m3u8")
            || low.starts_with("/api/")
            || low == "/api"
            || low.starts_with("/mcp/")
            || low == "/mcp"
            || low.starts_with("/ws/")
            || low == "/ws"
            || low.starts_with("/seerr/")
            || low == "/seerr"
            || low.starts_with("/sonarr/")
            || low == "/sonarr"
            || low.starts_with("/radarr/")
            || low == "/radarr"
            || low.starts_with("/lidarr/")
            || low == "/lidarr"
            || low.starts_with("/torznab/")
            || low == "/torznab"
            || low.starts_with("/livetv/")
            || low == "/livetv"
            || low.starts_with("/hdhr/")
            || low == "/hdhr"
            || low.starts_with("/xc/")
            || low == "/xc"
            || low == "/livez"
            || low == "/readyz"
            || low == "/healthz"
            || low == "/_edge/healthz"
        {
            return false;
        }
        true
    }

    pub fn build_key(
        &self,
        normalized_host: &str,
        route_name: &str,
        path_and_query: &str,
        accept_encoding: Option<&str>,
    ) -> String {
        let enc = normalize_accept_encoding(accept_encoding);
        format!("{normalized_host}|{route_name}|{path_and_query}|{enc}")
    }

    pub fn build_plain_key(
        &self,
        normalized_host: &str,
        route_name: &str,
        path_and_query: &str,
    ) -> String {
        format!("{normalized_host}|{route_name}|{path_and_query}|{PLAIN_CACHE_BUCKET}")
    }

    pub fn get(
        &self,
        key: &str,
        fallback_no_vary_key: Option<&str>,
    ) -> Option<Arc<CachedResponse>> {
        if !self.enabled {
            return None;
        }
        let now = Instant::now();
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());

        let hit_key = if st.entries.contains_key(key) {
            key
        } else if let Some(fb) = fallback_no_vary_key.filter(|fb| st.entries.contains_key(*fb)) {
            fb
        } else {
            self.misses.fetch_add(1, Ordering::Relaxed);
            return None;
        };

        let expired = st
            .entries
            .get(hit_key)
            .is_some_and(|e| e.response.expires_at <= now);
        if expired {
            if let Some(removed) = st.entries.remove(hit_key) {
                st.current_bytes = st.current_bytes.saturating_sub(removed.response.size_bytes);
            }
            st.compact_if_needed();
            self.sync_atomics(&st);
            self.misses.fetch_add(1, Ordering::Relaxed);
            return None;
        }

        // O(1)-amortized LRU promotion via generation-tagged queue.
        let gen = st.next_generation();
        let response = if let Some(entry) = st.entries.get_mut(hit_key) {
            entry.generation = gen;
            Arc::clone(&entry.response)
        } else {
            self.misses.fetch_add(1, Ordering::Relaxed);
            return None;
        };
        st.order.push_back((gen, hit_key.to_owned()));
        st.compact_if_needed();
        self.hits.fetch_add(1, Ordering::Relaxed);
        Some(response)
    }

    pub fn record_bypass(&self) {
        self.bypasses.fetch_add(1, Ordering::Relaxed);
    }

    /// Evaluate response cacheability and compute TTL if eligible.
    pub fn response_ttl(
        &self,
        path: &str,
        status: StatusCode,
        headers: &HeaderMap,
    ) -> Option<Duration> {
        if !self.enabled || status != StatusCode::OK {
            return None;
        }
        if headers.contains_key(header::SET_COOKIE)
            || headers.contains_key(header::AUTHORIZATION)
            || headers.contains_key(header::WWW_AUTHENTICATE)
        {
            return None;
        }

        // Strict Vary validation: reject `Vary: *` and ANY Vary header other than `Accept-Encoding`.
        for val in headers.get_all(header::VARY) {
            let s = val.to_str().ok()?;
            for token in s.split(',') {
                let t = token.trim();
                if t.is_empty() {
                    continue;
                }
                if t == "*" || !t.eq_ignore_ascii_case("accept-encoding") {
                    return None;
                }
            }
        }

        // Inspect ALL Cache-Control response headers; any prohibitive directive rejects caching.
        let mut s_maxage: Option<u64> = None;
        let mut max_age: Option<u64> = None;
        for val in headers.get_all(header::CACHE_CONTROL) {
            let s = val.to_str().ok()?;
            let low = s.to_ascii_lowercase();
            for part in low.split(',') {
                let trimmed = part.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let (name, value) = match trimmed.split_once('=') {
                    Some((k, v)) => (k.trim(), Some(v.trim().trim_matches('"'))),
                    None => (trimmed, None),
                };
                if name == "no-store" || name == "private" || name == "no-cache" {
                    return None;
                }
                if name == "s-maxage" {
                    let secs = value?.parse::<u64>().ok()?;
                    if secs == 0 {
                        return None;
                    }
                    s_maxage = Some(s_maxage.map_or(secs, |prev| prev.min(secs)));
                } else if name == "max-age" {
                    let secs = value?.parse::<u64>().ok()?;
                    if secs == 0 {
                        return None;
                    }
                    max_age = Some(max_age.map_or(secs, |prev| prev.min(secs)));
                }
            }
        }

        if let Some(secs) = s_maxage.or(max_age) {
            return Some(Duration::from_secs(secs).min(self.max_ttl));
        }

        if self.is_default_cacheable_path(path) && !self.default_ttl.is_zero() {
            return Some(self.default_ttl.min(self.max_ttl));
        }
        None
    }

    /// Returns whether the stored cache key should vary by `Accept-Encoding`.
    pub fn varies_by_accept_encoding(headers: &HeaderMap) -> bool {
        headers
            .get_all(header::VARY)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .any(|v| {
                v.split(',')
                    .any(|token| token.trim().eq_ignore_ascii_case("accept-encoding"))
            })
    }

    /// Verify that a response's `Content-Encoding` is safe to cache under the client's
    /// normalized `Accept-Encoding` bucket without cross-encoding poisoning.
    pub fn response_encoding_compatible(
        resp_headers: &HeaderMap,
        accept_encoding: Option<&str>,
    ) -> bool {
        let parsed_ae = ParsedAcceptEncoding::parse(accept_encoding);
        if parsed_ae.has_unknown_positive {
            return false;
        }

        let mut resp_codings = Vec::new();
        for val in resp_headers.get_all(header::CONTENT_ENCODING) {
            let Ok(s) = val.to_str() else {
                return false;
            };
            for tok in s.split(',') {
                let t = tok.trim().to_ascii_lowercase();
                if !t.is_empty() {
                    resp_codings.push(t);
                }
            }
        }

        if resp_codings.is_empty() || (resp_codings.len() == 1 && resp_codings[0] == "identity") {
            return !parsed_ae.identity_rejected;
        }

        // Compressed responses must declare a single known encoding, vary on Accept-Encoding
        // (so they never land in the plain fallback bucket), and match an accepted coding.
        if resp_codings.len() != 1 || !Self::varies_by_accept_encoding(resp_headers) {
            return false;
        }

        match resp_codings[0].as_str() {
            "br" => parsed_ae.br,
            "gzip" | "x-gzip" => parsed_ae.gzip,
            "deflate" => parsed_ae.deflate,
            "zstd" => parsed_ae.zstd,
            _ => false,
        }
    }

    pub fn insert(
        &self,
        key: String,
        status: StatusCode,
        headers: &HeaderMap,
        body: Bytes,
        ttl: Duration,
    ) -> bool {
        if !self.enabled || body.len() > self.max_entry_bytes {
            return false;
        }
        let mut filtered_headers = copy_cacheable_headers(headers);
        if !filtered_headers.contains_key(header::CONTENT_LENGTH) {
            if let Ok(v) = HeaderValue::from_str(&body.len().to_string()) {
                filtered_headers.insert(header::CONTENT_LENGTH, v);
            }
        }

        let approx_header_bytes: usize = filtered_headers
            .iter()
            .map(|(k, v)| k.as_str().len() + v.as_bytes().len() + 4)
            .sum();
        let size_bytes = key
            .len()
            .saturating_add(approx_header_bytes)
            .saturating_add(body.len())
            .max(MIN_ENTRY_ACCOUNTING_BYTES);

        if size_bytes > self.max_bytes {
            return false;
        }

        let now = Instant::now();
        let response = Arc::new(CachedResponse {
            status,
            headers: filtered_headers,
            body,
            inserted_at: now,
            expires_at: now + ttl,
            size_bytes,
        });

        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(old) = st.entries.remove(&key) {
            st.current_bytes = st.current_bytes.saturating_sub(old.response.size_bytes);
        }

        let mut evicted_count = 0u64;
        while st.entries.len() >= self.max_entries
            || st.current_bytes.saturating_add(size_bytes) > self.max_bytes
        {
            let Some((gen, oldest_key)) = st.order.pop_front() else {
                break;
            };
            let is_live = st
                .entries
                .get(&oldest_key)
                .is_some_and(|e| e.generation == gen);
            if !is_live {
                continue;
            }
            if let Some(old) = st.entries.remove(&oldest_key) {
                st.current_bytes = st.current_bytes.saturating_sub(old.response.size_bytes);
                evicted_count += 1;
            }
        }
        if evicted_count > 0 {
            self.evictions.fetch_add(evicted_count, Ordering::Relaxed);
        }

        let gen = st.next_generation();
        st.current_bytes = st.current_bytes.saturating_add(size_bytes);
        st.order.push_back((gen, key.clone()));
        st.entries.insert(
            key,
            CacheEntry {
                response,
                generation: gen,
            },
        );
        st.compact_if_needed();
        self.sync_atomics(&st);
        true
    }

    pub fn stats(&self) -> CacheStats {
        CacheStats {
            enabled: self.enabled,
            entries: self.entries_atomic.load(Ordering::Relaxed),
            max_entries: self.max_entries,
            current_bytes: self.current_bytes_atomic.load(Ordering::Relaxed),
            max_bytes: self.max_bytes,
            hits: self.hits.load(Ordering::Relaxed),
            misses: self.misses.load(Ordering::Relaxed),
            bypasses: self.bypasses.load(Ordering::Relaxed),
            evictions: self.evictions.load(Ordering::Relaxed),
        }
    }

    fn is_default_cacheable_path(&self, path: &str) -> bool {
        let low = path.to_ascii_lowercase();
        let is_static = low.starts_with("/assets/")
            || low.starts_with("/monarr_ui")
            || low.starts_with("/requests/icon-")
            || low == "/requests/manifest.webmanifest"
            || low == "/manifest.webmanifest"
            || low == "/favicon.svg";
        if is_static {
            return true;
        }
        if self.cache_hls_segments
            && low.starts_with("/media/hls/")
            && (low.ends_with(".m4s") || low.ends_with(".ts"))
        {
            return true;
        }
        false
    }

    fn sync_atomics(&self, st: &LruState) {
        self.current_bytes_atomic
            .store(st.current_bytes, Ordering::Relaxed);
        self.entries_atomic
            .store(st.entries.len(), Ordering::Relaxed);
    }
}

fn has_sensitive_query_param(query: &str) -> bool {
    const SENSITIVE_PARAMS: &[&str] = &[
        "token",
        "apikey",
        "api_key",
        "api-key",
        "x-plex-token",
        "x-emby-token",
        "x-mediabrowser-token",
        "sig",
        "signature",
        "passkey",
    ];
    for pair in query.split('&') {
        let name = pair.split('=').next().unwrap_or("").trim();
        if SENSITIVE_PARAMS
            .iter()
            .any(|p| name.eq_ignore_ascii_case(p))
        {
            return true;
        }
    }
    false
}

#[derive(Debug, Default)]
struct ParsedAcceptEncoding {
    br: bool,
    gzip: bool,
    deflate: bool,
    zstd: bool,
    identity_rejected: bool,
    has_unknown_positive: bool,
}

impl ParsedAcceptEncoding {
    fn parse(raw: Option<&str>) -> Self {
        let mut parsed = Self::default();
        let Some(val) = raw else {
            return parsed;
        };
        let mut saw_identity_positive = false;
        let mut wildcard_zero = false;

        for item in val.split(',') {
            let trimmed = item.trim();
            if trimmed.is_empty() {
                continue;
            }
            let mut parts = trimmed.split(';');
            let coding = parts.next().unwrap_or("").trim().to_ascii_lowercase();
            if coding.is_empty() {
                continue;
            }
            let mut q: Option<f32> = Some(1.0);
            for param in parts {
                let p = param.trim();
                if let Some((k, v)) = p.split_once('=') {
                    if k.trim().eq_ignore_ascii_case("q") {
                        match v.trim().parse::<f32>() {
                            Ok(val) if val.is_finite() && (0.0..=1.0).contains(&val) => {
                                q = Some(val);
                            }
                            _ => {
                                q = None;
                            }
                        }
                    }
                }
            }
            let Some(qval) = q else {
                continue;
            };
            if qval <= 0.0 {
                if coding == "identity" {
                    parsed.identity_rejected = true;
                } else if coding == "*" {
                    wildcard_zero = true;
                }
                continue;
            }
            match coding.as_str() {
                "br" => parsed.br = true,
                "gzip" | "x-gzip" => parsed.gzip = true,
                "deflate" => parsed.deflate = true,
                "zstd" => parsed.zstd = true,
                "identity" => saw_identity_positive = true,
                "*" => {}
                _ => parsed.has_unknown_positive = true,
            }
        }

        if wildcard_zero && !saw_identity_positive {
            parsed.identity_rejected = true;
        }
        parsed
    }

    fn canonical_bucket(&self) -> String {
        if self.has_unknown_positive {
            return "unsupported".to_string();
        }
        let mut tokens = Vec::with_capacity(4);
        if self.br {
            tokens.push("br");
        }
        if self.deflate {
            tokens.push("deflate");
        }
        if self.gzip {
            tokens.push("gzip");
        }
        if self.zstd {
            tokens.push("zstd");
        }
        if tokens.is_empty() {
            if self.identity_rejected {
                "none".to_string()
            } else {
                "identity".to_string()
            }
        } else {
            let mut out = tokens.join(",");
            if self.identity_rejected {
                out.push_str(",!id");
            }
            out
        }
    }
}

/// Normalize an `Accept-Encoding` header into a deterministic canonical bucket,
/// respecting `q=0` exclusions and keeping `zstd`/`deflate` and encoding sets distinct.
pub fn normalize_accept_encoding(raw: Option<&str>) -> String {
    ParsedAcceptEncoding::parse(raw).canonical_bucket()
}

/// Evaluate RFC 9110 weak ETag comparison against all `If-None-Match` request headers.
pub fn etag_matches_if_none_match(etag: &str, request_headers: &HeaderMap) -> bool {
    let target = strip_weak_prefix(etag.trim());
    if target.is_empty() {
        return false;
    }
    for val in request_headers.get_all(header::IF_NONE_MATCH) {
        let Ok(raw) = val.to_str() else {
            continue;
        };
        for candidate in split_etag_list(raw) {
            let c = candidate.trim();
            if c == "*" {
                return true;
            }
            if strip_weak_prefix(c) == target {
                return true;
            }
        }
    }
    false
}

fn strip_weak_prefix(tag: &str) -> &str {
    tag.strip_prefix("W/")
        .or_else(|| tag.strip_prefix("w/"))
        .unwrap_or(tag)
}

fn split_etag_list(raw: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut in_quotes = false;
    let bytes = raw.as_bytes();
    for (idx, &b) in bytes.iter().enumerate() {
        if b == b'"' {
            in_quotes = !in_quotes;
        } else if b == b',' && !in_quotes {
            out.push(&raw[start..idx]);
            start = idx + 1;
        }
    }
    if start <= raw.len() {
        out.push(&raw[start..]);
    }
    out
}

fn copy_cacheable_headers(src: &HeaderMap) -> HeaderMap {
    const KEEP: &[HeaderName] = &[
        header::CONTENT_TYPE,
        header::CONTENT_ENCODING,
        header::CONTENT_LENGTH,
        header::CACHE_CONTROL,
        header::ETAG,
        header::LAST_MODIFIED,
        header::VARY,
        header::ACCEPT_RANGES,
    ];
    let mut dst = HeaderMap::new();
    for name in KEEP {
        for val in src.get_all(name) {
            if let Ok(cloned) = HeaderValue::from_bytes(val.as_bytes()) {
                dst.append(name.clone(), cloned);
            }
        }
    }
    for (name, val) in src.iter() {
        if name
            .as_str()
            .to_ascii_lowercase()
            .starts_with("access-control-allow-")
        {
            if let Ok(cloned) = HeaderValue::from_bytes(val.as_bytes()) {
                dst.append(name.clone(), cloned);
            }
        }
    }
    dst
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bypasses_auth_cookie_range_query_and_private_responses() {
        let cache = EdgeCache::new(&EdgeCacheConfig::default());
        let h = HeaderMap::new();
        assert!(cache.is_request_cacheable(&Method::GET, "/assets/app.js", None, &h, true));
        assert!(!cache.is_request_cacheable(&Method::GET, "/assets/app.js", None, &h, false));
        assert!(!cache.is_request_cacheable(&Method::POST, "/assets/app.js", None, &h, true));
        assert!(!cache.is_request_cacheable(
            &Method::GET,
            "/media/hls/a/index.m3u8",
            None,
            &h,
            true
        ));
        assert!(!cache.is_request_cacheable(
            &Method::GET,
            "/media/hls/a/index.M3U8",
            None,
            &h,
            true
        ));
        assert!(!cache.is_request_cacheable(&Method::GET, "/api/v1/status", None, &h, true));
        assert!(!cache.is_request_cacheable(
            &Method::GET,
            "/assets/app.js",
            Some("token=secret"),
            &h,
            true
        ));
        assert!(!cache.is_request_cacheable(
            &Method::GET,
            "/assets/app.js",
            Some("v=1&api_key=abc"),
            &h,
            true
        ));

        for (hdr, val) in [
            ("authorization", "Bearer x"),
            ("cookie", "monarr_session=abc"),
            ("range", "bytes=0-10"),
            ("x-api-key", "k"),
            ("x-emby-token", "emby-tok"),
            ("x-mediabrowser-token", "mb-tok"),
            ("x-plex-token", "plex-tok"),
            ("cache-control", "no-cache"),
            ("cache-control", "no-store"),
            ("pragma", "no-cache"),
        ] {
            let mut hdrs = HeaderMap::new();
            hdrs.insert(
                HeaderName::from_bytes(hdr.as_bytes()).unwrap(),
                HeaderValue::from_str(val).unwrap(),
            );
            assert!(
                !cache.is_request_cacheable(&Method::GET, "/assets/app.js", None, &hdrs, true),
                "header {hdr}: {val} must bypass cache"
            );
        }

        // Multi-header Cache-Control: second header with private must reject caching.
        let mut resp_multi = HeaderMap::new();
        resp_multi.append(
            header::CACHE_CONTROL,
            HeaderValue::from_static("public, max-age=120"),
        );
        resp_multi.append(header::CACHE_CONTROL, HeaderValue::from_static("private"));
        assert!(cache
            .response_ttl("/assets/app.js", StatusCode::OK, &resp_multi)
            .is_none());

        // Vary: * and Vary: Origin must reject caching.
        let mut resp_vary_star = HeaderMap::new();
        resp_vary_star.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("public, max-age=60"),
        );
        resp_vary_star.insert(header::VARY, HeaderValue::from_static("*"));
        assert!(cache
            .response_ttl("/assets/app.js", StatusCode::OK, &resp_vary_star)
            .is_none());

        let mut resp_vary_origin = HeaderMap::new();
        resp_vary_origin.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("public, max-age=60"),
        );
        resp_vary_origin.insert(
            header::VARY,
            HeaderValue::from_static("Accept-Encoding, Origin"),
        );
        assert!(cache
            .response_ttl("/assets/app.js", StatusCode::OK, &resp_vary_origin)
            .is_none());

        let mut resp_sc = HeaderMap::new();
        resp_sc.insert(header::SET_COOKIE, HeaderValue::from_static("a=b"));
        resp_sc.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("public, max-age=60"),
        );
        assert!(cache
            .response_ttl("/assets/app.js", StatusCode::OK, &resp_sc)
            .is_none());
    }

    #[test]
    fn evicts_lru_on_byte_cap_and_max_entries_cap() {
        let cache = EdgeCache::new(&EdgeCacheConfig {
            enabled: true,
            max_bytes: 160,
            max_entry_bytes: 64,
            max_entries: 16,
            default_ttl_secs: 60,
            max_ttl_secs: 60,
            cache_hls_segments: false,
        });
        let h = HeaderMap::new();
        // Each small entry accounts for at least 64 bytes -> max 2 entries in 160 bytes.
        assert!(cache.insert(
            "k1".into(),
            StatusCode::OK,
            &h,
            Bytes::from_static(b"12345"),
            Duration::from_secs(60)
        ));
        assert!(cache.insert(
            "k2".into(),
            StatusCode::OK,
            &h,
            Bytes::from_static(b"abcde"),
            Duration::from_secs(60)
        ));
        // Touch k1 so k2 becomes least-recently-used.
        assert!(cache.get("k1", None).is_some());
        assert!(cache.insert(
            "k3".into(),
            StatusCode::OK,
            &h,
            Bytes::from_static(b"vwxyz"),
            Duration::from_secs(60)
        ));

        assert!(cache.get("k2", None).is_none());
        assert!(cache.get("k1", None).is_some());
        assert!(cache.get("k3", None).is_some());
        assert_eq!(cache.stats().evictions, 1);

        // Zero-byte entries are still bounded by max_entries.
        let entry_capped = EdgeCache::new(&EdgeCacheConfig {
            enabled: true,
            max_bytes: 1024 * 1024,
            max_entry_bytes: 1024,
            max_entries: 3,
            default_ttl_secs: 60,
            max_ttl_secs: 60,
            cache_hls_segments: false,
        });
        for i in 0..10 {
            assert!(entry_capped.insert(
                format!("empty-{i}"),
                StatusCode::OK,
                &h,
                Bytes::new(),
                Duration::from_secs(60),
            ));
        }
        assert_eq!(entry_capped.stats().entries, 3);
        assert_eq!(entry_capped.stats().evictions, 7);
    }

    #[test]
    fn accept_encoding_qvalues_and_content_encoding_compatibility() {
        assert_eq!(normalize_accept_encoding(Some("br;q=0, gzip")), "gzip");
        assert_eq!(normalize_accept_encoding(Some("zstd")), "zstd");
        assert_eq!(normalize_accept_encoding(Some("deflate")), "deflate");
        assert_eq!(normalize_accept_encoding(Some("br, gzip")), "br,gzip");
        assert_eq!(normalize_accept_encoding(Some("br")), "br");
        assert_eq!(normalize_accept_encoding(None), "identity");

        let mut gz_with_vary = HeaderMap::new();
        gz_with_vary.insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
        gz_with_vary.insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
        assert!(EdgeCache::response_encoding_compatible(
            &gz_with_vary,
            Some("br;q=0, gzip")
        ));
        assert!(!EdgeCache::response_encoding_compatible(
            &gz_with_vary,
            Some("identity")
        ));

        let mut gz_no_vary = HeaderMap::new();
        gz_no_vary.insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
        assert!(!EdgeCache::response_encoding_compatible(
            &gz_no_vary,
            Some("gzip")
        ));
    }

    #[test]
    fn weak_etag_matching_supports_lists_and_wildcard() {
        let mut h = HeaderMap::new();
        h.insert(
            header::IF_NONE_MATCH,
            HeaderValue::from_static("W/\"abc\", \"def\""),
        );
        assert!(etag_matches_if_none_match("\"abc\"", &h));
        assert!(etag_matches_if_none_match("W/\"def\"", &h));
        assert!(!etag_matches_if_none_match("\"xyz\"", &h));

        let mut star = HeaderMap::new();
        star.insert(header::IF_NONE_MATCH, HeaderValue::from_static("*"));
        assert!(etag_matches_if_none_match("\"anything\"", &star));
    }

    #[test]
    fn get_returns_shared_arc_on_repeat_hits_and_supports_fallback() {
        let cache = EdgeCache::new(&EdgeCacheConfig::default());
        let mut headers = HeaderMap::new();
        headers.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("public, max-age=60"),
        );
        assert!(cache.insert(
            "host|route|/a.js|__plain__".to_string(),
            StatusCode::OK,
            &headers,
            Bytes::from_static(b"ok"),
            Duration::from_secs(60),
        ));
        let first = cache
            .get("host|route|/a.js|gzip", Some("host|route|/a.js|__plain__"))
            .expect("fallback hit");
        let second = cache
            .get("host|route|/a.js|__plain__", None)
            .expect("direct hit");
        assert!(Arc::ptr_eq(&first, &second));
    }

    #[tokio::test]
    async fn singleflight_coalesces_concurrent_misses_and_cleans_up_on_drop() {
        let cache = Arc::new(EdgeCache::new(&EdgeCacheConfig::default()));
        let key = "host|primary|/assets/slow.js|identity";

        let leader_guard = match cache.acquire_inflight(key) {
            InflightAcquire::Leader(guard) => guard,
            InflightAcquire::Wait(_) => panic!("first acquirer must be leader"),
        };

        let mut followers = Vec::new();
        for _ in 0..7 {
            let cache_clone = Arc::clone(&cache);
            followers.push(tokio::spawn(async move {
                match cache_clone.acquire_inflight(key) {
                    InflightAcquire::Wait(notify) => {
                        cache_clone
                            .wait_inflight(key, notify, Duration::from_secs(2))
                            .await;
                        cache_clone
                            .get(key, None)
                            .expect("cache populated by leader")
                    }
                    InflightAcquire::Leader(_) => panic!("concurrent acquirer must wait"),
                }
            }));
        }

        // Give followers a moment to register, then populate cache and release guard.
        tokio::time::sleep(Duration::from_millis(25)).await;
        let mut headers = HeaderMap::new();
        headers.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("public, max-age=60"),
        );
        assert!(cache.insert(
            key.to_string(),
            StatusCode::OK,
            &headers,
            Bytes::from_static(b"coalesced-payload"),
            Duration::from_secs(60),
        ));
        drop(leader_guard);

        for f in followers {
            let cached = f.await.unwrap();
            assert_eq!(&cached.body[..], b"coalesced-payload");
        }

        // Dropping a leader guard without inserting (e.g. panic/error) still wakes followers
        // and allows a new leader to acquire the key cleanly.
        let uncacheable_key = "host|primary|/assets/err.js|identity";
        let g = match cache.acquire_inflight(uncacheable_key) {
            InflightAcquire::Leader(g) => g,
            InflightAcquire::Wait(_) => panic!("expected leader"),
        };
        let wait_notify = match cache.acquire_inflight(uncacheable_key) {
            InflightAcquire::Wait(n) => n,
            InflightAcquire::Leader(_) => panic!("expected waiter"),
        };
        // Drop leader BEFORE follower calls wait_inflight -> must not hang (no missed wakeup!).
        drop(g);
        tokio::time::timeout(
            Duration::from_millis(250),
            cache.wait_inflight(uncacheable_key, wait_notify, Duration::from_secs(5)),
        )
        .await
        .expect("follower must not miss wakeup when leader drops early");

        assert!(matches!(
            cache.acquire_inflight(uncacheable_key),
            InflightAcquire::Leader(_)
        ));
    }
}
