//! Torznab & Newznab XML server service (`?t=caps`, `search`, `tvsearch`, `movie`,
//! `music`, `book`, and opaque token-protected `/download` proxy).
//!
//! Uses `quick_xml::Writer` capped at 250 items / 2 MiB and a bounded 4,096-entry
//! `TorznabDownloadTokenCache` so tracker passkeys/authkeys never leave Monarr in XML feeds.

use crate::categories::standard_newznab_categories;
use crate::download::{
    DownloadedReleasePayload, TorrentDownloadRequest, DEFAULT_MAX_TORRENT_BYTES,
};
use crate::IndexerHub;
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use monarr_core::{
    prowlarr_stable_id, redact_embedded_urls, strip_invalid_xml_chars, ExternalIdScheme,
    IndexerSearchIntent, MediaKind, MonarrError, ReleaseCandidate, Result, SearchQuery,
    SecretString,
};
use monarr_kernel::LruCache;
use quick_xml::events::{BytesDecl, BytesEnd, BytesStart, BytesText, Event};
use quick_xml::Writer;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Cursor;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use uuid::Uuid;

pub const MAX_TORZNAB_TOKENS: usize = 4_096;
pub const TORZNAB_TOKEN_TTL_MINS: i64 = 15;
pub const MAX_TORZNAB_ITEMS: usize = 250;
pub const MAX_TORZNAB_XML_BYTES: usize = 2 * 1024 * 1024;
const RSS_CACHE_FRESH_SECS: i64 = 60;

// indexer_health survives replacement and mixes tests, searches and downloads.
// Filter only by observations made on this client. An old in-flight request
// retains the old Arc and cannot set a verdict on its replacement.
#[derive(Clone, Default)]
pub(super) struct FilterObservations(Arc<Mutex<FilterState>>);

#[derive(Clone, Copy, Default)]
struct FilterState {
    last_test: Option<bool>,
    failures: u8,
    valid_until: Option<Instant>,
}

impl FilterObservations {
    pub(super) fn record_probe(&self, success: bool) {
        let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        state.last_test = Some(success);
        state.record(success);
    }

    pub(super) fn record_search(&self, success: bool) {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .record(success);
    }
}

impl FilterState {
    fn record(&mut self, success: bool) {
        // Jackett BaseIndexer uses twice the cache TTL for health and a
        // ten-minute exponential error window capped at one day.
        let seconds = if success {
            self.failures = 0;
            2 * RSS_CACHE_FRESH_SECS as u64
        } else {
            let seconds = (600_u64 << self.failures.min(8)).min(86_400);
            self.failures = self.failures.saturating_add(1);
            seconds
        };
        self.valid_until = Some(Instant::now() + Duration::from_secs(seconds));
    }

    fn status(&self, now: Instant) -> &'static str {
        match self.valid_until {
            Some(until) if until > now && self.failures == 0 => "healthy",
            Some(until) if until > now => "failing",
            _ => "unknown",
        }
    }
}

enum Predicate<'a> {
    All,
    IndexerId(&'a str),
    Tag(i64),
    Privacy(&'a str),
    Language(&'a str),
    Test(bool),
    Status(&'a str),
}

struct FilterClause<'a> {
    predicate: Predicate<'a>,
    invert: bool,
}

fn valid_indexer_id_token(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

pub(super) fn privacy_type(raw: &str) -> Option<&'static str> {
    match raw.to_ascii_lowercase().as_str() {
        "public" => Some("public"),
        "private" => Some("private"),
        "semi-public" | "semipublic" => Some("semi-public"),
        _ => None,
    }
}

fn valid_language(value: &str) -> bool {
    let mut parts = value.split('-');
    let primary = parts.next().unwrap_or_default();
    (2..=3).contains(&primary.len())
        && primary.bytes().all(|b| b.is_ascii_alphabetic())
        && parts.all(|part| {
            (1..=8).contains(&part.len()) && part.bytes().all(|b| b.is_ascii_alphanumeric())
        })
}

fn parse_filter<'a>(
    expression: &'a str,
    routes: &crate::app_sync::ResourceProjection,
    known_ids: &HashSet<String>,
) -> std::result::Result<Vec<Vec<FilterClause<'a>>>, &'static str> {
    if expression.split([',', '+']).count() > 16 {
        return Err("Invalid indexer filter");
    }
    // Validate every branch before selection, including the unused side of OR.
    let mut branches = Vec::new();
    for branch in expression.split(',') {
        if branch.is_empty() {
            return Err("Invalid indexer filter");
        }
        let mut clauses = Vec::new();
        for raw in branch.split('+') {
            if raw.is_empty() {
                return Err("Invalid indexer filter");
            }
            let test = raw.trim_start_matches('!');
            if test.is_empty() {
                return Err("Invalid indexer filter");
            }
            let invert = (raw.len() - test.len()) % 2 == 1;
            let predicate = if let Some((key, value)) = test.split_once(':') {
                match key {
                    "tag" if !value.is_empty() => {
                        Predicate::Tag(routes.tag_by_label(value).ok_or("Unknown filter tag")?)
                    }
                    "type" if matches!(value, "public" | "private" | "semi-public") => {
                        Predicate::Privacy(value)
                    }
                    "lang"
                        if valid_language(value.strip_suffix('-').unwrap_or(value))
                            || (value.len() == 1 && value.as_bytes()[0].is_ascii_alphabetic()) =>
                    {
                        Predicate::Language(value)
                    }
                    "test" if matches!(value, "passed" | "failed") => {
                        Predicate::Test(value == "passed")
                    }
                    "status" if matches!(value, "healthy" | "failing" | "unknown") => {
                        Predicate::Status(value)
                    }
                    "id" if valid_indexer_id_token(value) => {
                        if invert && !known_ids.contains(value) {
                            return Err("Unknown filter indexer");
                        }
                        Predicate::IndexerId(value)
                    }
                    _ => return Err("Unsupported indexer filter"),
                }
            } else if test == "all" {
                Predicate::All
            } else if valid_indexer_id_token(test) {
                if invert && !known_ids.contains(test) {
                    return Err("Unknown filter indexer");
                }
                Predicate::IndexerId(test)
            } else {
                return Err("Invalid indexer filter");
            };
            clauses.push(FilterClause { predicate, invert });
        }
        branches.push(clauses);
    }
    Ok(branches)
}

fn matches_filter(
    provider: &crate::ManagedIndexer,
    routes: &crate::app_sync::ResourceProjection,
    branches: &[Vec<FilterClause<'_>>],
    now: Instant,
) -> bool {
    let state = *provider
        .filter_observations
        .0
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut tags = None;
    branches.iter().any(|branch| {
        branch.iter().all(|clause| {
            let matched = match clause.predicate {
                Predicate::All => Some(true),
                Predicate::IndexerId(id) => Some(
                    provider.cfg.id.eq_ignore_ascii_case(id)
                        || id
                            .parse::<i64>()
                            .ok()
                            .is_some_and(|n| n > 0 && prowlarr_stable_id(&provider.cfg.id) == n),
                ),
                Predicate::Tag(tag) => Some(
                    tags.get_or_insert_with(|| routes.tag_ids(&provider.cfg))
                        .contains(&tag),
                ),
                Predicate::Privacy(value) => provider.filter_privacy.map(|kind| kind == value),
                Predicate::Language(prefix) => provider
                    .filter_language
                    .as_deref()
                    .filter(|language| valid_language(language))
                    .map(|language| language.to_ascii_lowercase().starts_with(prefix)),
                Predicate::Test(passed) => state.last_test.map(|result| result == passed),
                Predicate::Status(status) => Some(state.status(now) == status),
            };
            // Missing language, privacy or test evidence cannot satisfy a
            // negative predicate. Unknown health is an explicit Jackett state.
            matched.is_some_and(|hit| hit != clause.invert)
        })
    })
}

#[derive(Clone)]
pub(super) struct DownloadScope {
    pub revision: u64,
    pub client: std::sync::Weak<dyn monarr_core::IndexerClient>,
}

#[derive(Clone)]
pub struct TorznabTokenEntry {
    pub indexer_id: String,
    pub download_url: SecretString,
    pub title: String,
    pub protocol: String,
    pub expires_at: DateTime<Utc>,
    scope: Option<DownloadScope>,
}

/// Bounded 4,096-entry, 15-minute TTL cache mapping opaque 128-bit hex tokens to
/// upstream tracker download URLs without exposing passkeys in Torznab XML.
#[derive(Clone)]
pub struct TorznabDownloadTokenCache {
    inner: Arc<Mutex<LruCache<String, TorznabTokenEntry>>>,
}

impl Default for TorznabDownloadTokenCache {
    fn default() -> Self {
        Self::new()
    }
}

impl TorznabDownloadTokenCache {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(LruCache::new(MAX_TORZNAB_TOKENS))),
        }
    }

    pub fn issue(
        &self,
        indexer_id: &str,
        download_url: &str,
        title: &str,
        protocol: &str,
    ) -> String {
        self.issue_scoped(indexer_id, download_url, title, protocol, None)
    }

    pub(super) fn issue_scoped(
        &self,
        indexer_id: &str,
        download_url: &str,
        title: &str,
        protocol: &str,
        scope: Option<DownloadScope>,
    ) -> String {
        let token = Uuid::new_v4().simple().to_string();
        let entry = TorznabTokenEntry {
            indexer_id: indexer_id.to_string(),
            download_url: SecretString::new(download_url),
            title: title.to_string(),
            protocol: protocol.to_string(),
            scope,
            expires_at: Utc::now() + ChronoDuration::minutes(TORZNAB_TOKEN_TTL_MINS),
        };
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.insert(token.clone(), entry);
        token
    }

    pub fn take_or_peek(
        &self,
        token: &str,
        expected_indexer_id: &str,
    ) -> Option<TorznabTokenEntry> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let entry = guard.get(&token.trim().to_string())?.clone();
        if Utc::now() >= entry.expires_at {
            guard.remove(&token.trim().to_string());
            return None;
        }
        if expected_indexer_id != "all" && entry.indexer_id != expected_indexer_id {
            return None;
        }
        Some(entry)
    }

    pub fn len(&self) -> usize {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Constant-time credential comparison for `?apikey=` / `X-Api-Key`.
pub fn validate_torznab_api_key(provided: Option<&str>, expected: Option<&str>) -> bool {
    let Some(exp) = expected.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    let Some(prov) = provided.map(str::trim) else {
        return false;
    };
    let a = prov.as_bytes();
    let b = exp.as_bytes();
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TorznabApiRequest {
    pub t: Option<String>,
    pub q: Option<String>,
    pub cat: Option<String>,
    pub season: Option<u32>,
    pub ep: Option<u32>,
    pub tvdbid: Option<u64>,
    pub tmdbid: Option<u64>,
    pub imdbid: Option<String>,
    pub rid: Option<u64>,
    pub year: Option<u16>,
    pub limit: Option<usize>,
    pub offset: Option<usize>,
    pub apikey: Option<String>,
    pub extended: Option<u8>,
    #[serde(default)]
    pub extra_params: BTreeMap<String, String>,
}

#[derive(Debug, Clone)]
pub struct TorznabProxyResponse {
    pub status_code: u16,
    pub content_type: String,
    pub retry_after_secs: Option<u64>,
    pub body: String,
}

impl TorznabProxyResponse {
    pub fn ok_xml(body: String) -> Self {
        Self {
            status_code: 200,
            content_type: "application/xml; charset=utf-8".to_string(),
            retry_after_secs: None,
            body,
        }
    }

    pub fn ok_rss(body: String) -> Self {
        Self {
            status_code: 200,
            content_type: "application/rss+xml; charset=utf-8".to_string(),
            retry_after_secs: None,
            body,
        }
    }

    pub fn error(
        status_code: u16,
        code: u16,
        description: &str,
        retry_after_secs: Option<u64>,
    ) -> Self {
        Self {
            status_code,
            content_type: "application/xml; charset=utf-8".to_string(),
            retry_after_secs,
            body: render_error_xml(code, description),
        }
    }
}

pub fn render_error_xml(code: u16, description: &str) -> String {
    let mut writer = Writer::new(Cursor::new(Vec::new()));
    let _ = writer.write_event(Event::Decl(BytesDecl::new("1.0", Some("UTF-8"), None)));
    let mut elem = BytesStart::new("error");
    let code_s = code.to_string();
    let safe_desc = redact_embedded_urls(description);
    elem.push_attribute(("code", code_s.as_str()));
    elem.push_attribute(("description", strip_invalid_xml_chars(&safe_desc).as_ref()));
    let _ = writer.write_event(Event::Empty(elem));
    String::from_utf8(writer.into_inner().into_inner()).unwrap_or_default()
}

fn write_text_elem(writer: &mut Writer<Cursor<Vec<u8>>>, tag: &str, text: &str) -> Result<()> {
    writer
        .write_event(Event::Start(BytesStart::new(tag)))
        .map_err(|e| MonarrError::Internal(format!("xml start {tag}: {e}")))?;
    writer
        .write_event(Event::Text(BytesText::new(&strip_invalid_xml_chars(text))))
        .map_err(|e| MonarrError::Internal(format!("xml text {tag}: {e}")))?;
    writer
        .write_event(Event::End(BytesEnd::new(tag)))
        .map_err(|e| MonarrError::Internal(format!("xml end {tag}: {e}")))?;
    Ok(())
}

fn write_torznab_attr(writer: &mut Writer<Cursor<Vec<u8>>>, name: &str, value: &str) -> Result<()> {
    let mut elem = BytesStart::new("torznab:attr");
    elem.push_attribute(("name", name));
    elem.push_attribute(("value", strip_invalid_xml_chars(value).as_ref()));
    writer
        .write_event(Event::Empty(elem))
        .map_err(|e| MonarrError::Internal(format!("xml attr {name}: {e}")))?;
    Ok(())
}

/// Pure in-memory `<caps>` synthesis (< 5 ms, zero upstream tracker calls).
pub fn render_caps_xml(
    server_title: &str,
    supported_id_schemes: &[ExternalIdScheme],
    configured_categories: &[u32],
) -> Result<String> {
    render_caps_xml_with_kinds(
        server_title,
        supported_id_schemes,
        configured_categories,
        &[],
        true,
    )
}

fn render_caps_xml_with_kinds(
    server_title: &str,
    supported_id_schemes: &[ExternalIdScheme],
    configured_categories: &[u32],
    supported_kinds: &[MediaKind],
    allow_empty_fallback: bool,
) -> Result<String> {
    let mut writer = Writer::new(Cursor::new(Vec::with_capacity(2048)));
    writer
        .write_event(Event::Decl(BytesDecl::new("1.0", Some("UTF-8"), None)))
        .map_err(|e| MonarrError::Internal(e.to_string()))?;

    writer
        .write_event(Event::Start(BytesStart::new("caps")))
        .map_err(|e| MonarrError::Internal(e.to_string()))?;

    let mut srv = BytesStart::new("server");
    srv.push_attribute(("title", server_title));
    writer
        .write_event(Event::Empty(srv))
        .map_err(|e| MonarrError::Internal(e.to_string()))?;

    let mut limits = BytesStart::new("limits");
    limits.push_attribute(("max", "250"));
    limits.push_attribute(("default", "100"));
    writer
        .write_event(Event::Empty(limits))
        .map_err(|e| MonarrError::Internal(e.to_string()))?;

    let fallback_ids = allow_empty_fallback && supported_id_schemes.is_empty();
    let mut tv_params = vec!["q", "season", "ep"];
    let mut movie_params = vec!["q"];
    if supported_id_schemes.contains(&ExternalIdScheme::Tvdb) || fallback_ids {
        tv_params.push("tvdbid");
    }
    if supported_id_schemes.contains(&ExternalIdScheme::Imdb) || fallback_ids {
        tv_params.push("imdbid");
        movie_params.push("imdbid");
    }
    if supported_id_schemes.contains(&ExternalIdScheme::Tmdb) || fallback_ids {
        tv_params.push("tmdbid");
        movie_params.push("tmdbid");
    }
    if supported_id_schemes.contains(&ExternalIdScheme::TvMaze) {
        tv_params.push("rid");
    }

    writer
        .write_event(Event::Start(BytesStart::new("searching")))
        .map_err(|e| MonarrError::Internal(e.to_string()))?;

    let effective_kinds: Vec<MediaKind> = if !supported_kinds.is_empty() {
        supported_kinds.to_vec()
    } else if !configured_categories.is_empty() {
        crate::infer_supported_kinds(configured_categories)
    } else {
        Vec::new()
    };
    let all_available = allow_empty_fallback && effective_kinds.is_empty();
    let has_kind = |kind: MediaKind| {
        if !allow_empty_fallback && effective_kinds.is_empty() && configured_categories.is_empty() {
            return false;
        }
        all_available || effective_kinds.is_empty() || effective_kinds.contains(&kind)
    };
    let search_avail = if !allow_empty_fallback
        && effective_kinds.is_empty()
        && configured_categories.is_empty()
    {
        "no"
    } else {
        "yes"
    };

    for (tag, avail, params) in [
        ("search", search_avail, "q".to_string()),
        (
            "tv-search",
            if has_kind(MediaKind::Tv) { "yes" } else { "no" },
            tv_params.join(","),
        ),
        (
            "movie-search",
            if has_kind(MediaKind::Movie) {
                "yes"
            } else {
                "no"
            },
            movie_params.join(","),
        ),
        (
            "music-search",
            if has_kind(MediaKind::Music) {
                "yes"
            } else {
                "no"
            },
            "q".to_string(),
        ),
        (
            "book-search",
            if has_kind(MediaKind::Book) {
                "yes"
            } else {
                "no"
            },
            "q".to_string(),
        ),
    ] {
        let mut s = BytesStart::new(tag);
        s.push_attribute(("available", avail));
        s.push_attribute(("supportedParams", params.as_str()));
        writer
            .write_event(Event::Empty(s))
            .map_err(|e| MonarrError::Internal(e.to_string()))?;
    }

    writer
        .write_event(Event::End(BytesEnd::new("searching")))
        .map_err(|e| MonarrError::Internal(e.to_string()))?;

    writer
        .write_event(Event::Start(BytesStart::new("categories")))
        .map_err(|e| MonarrError::Internal(e.to_string()))?;

    let fallback_cats = allow_empty_fallback && configured_categories.is_empty();
    let all_cats = standard_newznab_categories();
    for &(parent_id, parent_name) in all_cats.iter().filter(|(id, _)| id % 1000 == 0) {
        let include_parent = fallback_cats
            || configured_categories
                .iter()
                .any(|&c| c == parent_id || (c / 1000 == parent_id / 1000));
        if !include_parent {
            continue;
        }
        let mut cat_el = BytesStart::new("category");
        let pid_s = parent_id.to_string();
        cat_el.push_attribute(("id", pid_s.as_str()));
        cat_el.push_attribute(("name", parent_name));
        writer
            .write_event(Event::Start(cat_el))
            .map_err(|e| MonarrError::Internal(e.to_string()))?;

        for &(sub_id, sub_name) in all_cats
            .iter()
            .filter(|(id, _)| *id != parent_id && id / 1000 == parent_id / 1000)
        {
            let include_sub = fallback_cats
                || configured_categories
                    .iter()
                    .any(|&c| c == sub_id || c == parent_id);
            if !include_sub {
                continue;
            }
            let mut sub_el = BytesStart::new("subcat");
            let sid_s = sub_id.to_string();
            sub_el.push_attribute(("id", sid_s.as_str()));
            sub_el.push_attribute(("name", sub_name));
            writer
                .write_event(Event::Empty(sub_el))
                .map_err(|e| MonarrError::Internal(e.to_string()))?;
        }

        writer
            .write_event(Event::End(BytesEnd::new("category")))
            .map_err(|e| MonarrError::Internal(e.to_string()))?;
    }

    writer
        .write_event(Event::End(BytesEnd::new("categories")))
        .map_err(|e| MonarrError::Internal(e.to_string()))?;
    writer
        .write_event(Event::End(BytesEnd::new("caps")))
        .map_err(|e| MonarrError::Internal(e.to_string()))?;

    Ok(String::from_utf8(writer.into_inner().into_inner()).unwrap_or_default())
}

#[derive(Debug, Clone, Default)]
pub struct IndexerSeedGoals {
    pub seed_ratio: Option<f64>,
    pub seed_time_mins: Option<u64>,
}

fn nzb_protocol(protocol: &str) -> bool {
    ["usenet", "nzb", "newznab"]
        .iter()
        .any(|p| protocol.trim().eq_ignore_ascii_case(p))
}

fn release_mime(nzb: bool) -> &'static str {
    if nzb {
        "application/x-nzb"
    } else {
        "application/x-bittorrent"
    }
}

// This is called only after download::validate_torrent_or_nzb_payload. The
// bytes must agree with the protocol offered to the consumer in the feed.
fn normalize_download(
    entry: &TorznabTokenEntry,
    mut payload: DownloadedReleasePayload,
) -> Result<DownloadedReleasePayload> {
    let is_nzb = payload.bytes.first() != Some(&b'd');
    if is_nzb != nzb_protocol(&entry.protocol) {
        return Err(MonarrError::Indexer {
            indexer: entry.indexer_id.clone(),
            message: "Downloaded document does not match the advertised release protocol".into(),
        });
    }
    let suffix = if is_nzb { ".nzb" } else { ".torrent" };
    payload.content_type = Some(release_mime(is_nzb).into());
    // Never derive a filename from the signed URL. Fall back to an opaque
    // basename for absent, unsafe or contradictory attachment metadata.
    let filename = payload.filename.filter(|name| {
        name.len() <= 200
            && name.len() > suffix.len()
            && !name.starts_with('.')
            && !name.contains(['/', '\\', '"', '?', '#'])
            && !name.chars().any(char::is_control)
            && name.to_ascii_lowercase().ends_with(suffix)
    });
    payload.filename = Some(filename.unwrap_or_else(|| format!("release{suffix}")));
    Ok(payload)
}

/// Serialize `ReleaseCandidate` items into Torznab RSS 2.0 XML with opaque proxy download tokens.
pub fn render_search_rss_xml(
    channel_title: &str,
    candidates: &[ReleaseCandidate],
    tokens: &TorznabDownloadTokenCache,
    download_prefix: &str,
    apikey_param: Option<&str>,
    seed_goals_by_indexer: &HashMap<String, IndexerSeedGoals>,
) -> Result<String> {
    render_scoped_rss(
        channel_title,
        candidates,
        0,
        candidates.len(),
        tokens,
        download_prefix,
        apikey_param,
        seed_goals_by_indexer,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn render_scoped_rss(
    channel_title: &str,
    candidates: &[ReleaseCandidate],
    offset: usize,
    total: usize,
    tokens: &TorznabDownloadTokenCache,
    download_prefix: &str,
    apikey_param: Option<&str>,
    seed_goals_by_indexer: &HashMap<String, IndexerSeedGoals>,
    scopes: Option<&HashMap<String, DownloadScope>>,
) -> Result<String> {
    let mut writer = Writer::new(Cursor::new(Vec::with_capacity(8192)));
    writer
        .write_event(Event::Decl(BytesDecl::new("1.0", Some("UTF-8"), None)))
        .map_err(|e| MonarrError::Internal(e.to_string()))?;

    let mut rss = BytesStart::new("rss");
    rss.push_attribute(("version", "2.0"));
    rss.push_attribute(("xmlns:atom", "http://www.w3.org/2005/Atom"));
    rss.push_attribute(("xmlns:torznab", "http://torznab.com/schemas/2015/feed"));
    writer
        .write_event(Event::Start(rss))
        .map_err(|e| MonarrError::Internal(e.to_string()))?;

    writer
        .write_event(Event::Start(BytesStart::new("channel")))
        .map_err(|e| MonarrError::Internal(e.to_string()))?;
    write_text_elem(&mut writer, "title", channel_title)?;
    write_text_elem(&mut writer, "description", "Monarr Torznab/Newznab Proxy")?;

    let mut resp = BytesStart::new("torznab:response");
    let offset_s = offset.to_string();
    let total_s = total.to_string();
    resp.push_attribute(("offset", offset_s.as_str()));
    resp.push_attribute(("total", total_s.as_str()));
    writer
        .write_event(Event::Empty(resp))
        .map_err(|e| MonarrError::Internal(e.to_string()))?;

    let prefix = download_prefix.trim_end_matches('/');
    for cand in candidates.iter().take(MAX_TORZNAB_ITEMS) {
        if writer.get_ref().get_ref().len() > MAX_TORZNAB_XML_BYTES {
            break;
        }
        let scope = scopes
            .map(|bindings| {
                bindings.get(&cand.indexer_id).cloned().ok_or_else(|| {
                    MonarrError::Policy("unexpected provider in filtered response".into())
                })
            })
            .transpose()?;
        let token = tokens.issue_scoped(
            &cand.indexer_id,
            &cand.download_url,
            &cand.title,
            &cand.protocol,
            scope,
        );
        let encoded_id: String =
            url::form_urlencoded::byte_serialize(cand.indexer_id.as_bytes()).collect();
        let encoded_tok: String = url::form_urlencoded::byte_serialize(token.as_bytes()).collect();
        let dl_url = match apikey_param.map(str::trim).filter(|s| !s.is_empty()) {
            Some(key) => {
                let encoded_key: String =
                    url::form_urlencoded::byte_serialize(key.as_bytes()).collect();
                format!("{prefix}/torznab/{encoded_id}/download?token={encoded_tok}&apikey={encoded_key}")
            }
            None => format!("{prefix}/torznab/{encoded_id}/download?token={encoded_tok}"),
        };
        let mime = release_mime(nzb_protocol(&cand.protocol));

        writer
            .write_event(Event::Start(BytesStart::new("item")))
            .map_err(|e| MonarrError::Internal(e.to_string()))?;

        write_text_elem(&mut writer, "title", &cand.title)?;

        let mut guid = BytesStart::new("guid");
        guid.push_attribute(("isPermaLink", "false"));
        writer
            .write_event(Event::Start(guid))
            .map_err(|e| MonarrError::Internal(e.to_string()))?;
        let guid_val = format!("{}:{}", cand.indexer_id, cand.id);
        writer
            .write_event(Event::Text(BytesText::new(&strip_invalid_xml_chars(
                &guid_val,
            ))))
            .map_err(|e| MonarrError::Internal(e.to_string()))?;
        writer
            .write_event(Event::End(BytesEnd::new("guid")))
            .map_err(|e| MonarrError::Internal(e.to_string()))?;

        let pub_date = cand.published_at.unwrap_or_else(Utc::now).to_rfc2822();
        write_text_elem(&mut writer, "pubDate", &pub_date)?;
        let size_str = cand.size_bytes.to_string();
        write_text_elem(&mut writer, "size", &size_str)?;
        write_text_elem(&mut writer, "link", &dl_url)?;

        let mut enc = BytesStart::new("enclosure");
        enc.push_attribute(("url", dl_url.as_str()));
        enc.push_attribute(("length", size_str.as_str()));
        enc.push_attribute(("type", mime));
        writer
            .write_event(Event::Empty(enc))
            .map_err(|e| MonarrError::Internal(e.to_string()))?;

        for &cat in &cand.categories {
            let cs = cat.to_string();
            write_torznab_attr(&mut writer, "category", &cs)?;
        }
        write_torznab_attr(&mut writer, "size", &size_str)?;

        if let Some(seeders) = cand.seeders {
            let ss = seeders.to_string();
            write_torznab_attr(&mut writer, "seeders", &ss)?;
            let peers = seeders.saturating_add(cand.leechers.unwrap_or(0));
            let ps = peers.to_string();
            write_torznab_attr(&mut writer, "peers", &ps)?;
        }
        if let Some(grabs) = cand.extra.get("grabs") {
            write_torznab_attr(&mut writer, "grabs", grabs)?;
        }
        if let Some(ref hash) = cand.info_hash {
            write_torznab_attr(&mut writer, "infohash", hash)?;
        }
        if let Some(ref imdb) = cand.imdb_id {
            let digits = imdb.trim().trim_start_matches("tt");
            if !digits.is_empty() {
                write_torznab_attr(&mut writer, "imdbid", digits)?;
            }
        }
        if let Some(tmdb) = cand.tmdb_id {
            let ts = tmdb.to_string();
            write_torznab_attr(&mut writer, "tmdbid", &ts)?;
        }
        if let Some(tvdb) = cand.tvdb_id {
            let tvs = tvdb.to_string();
            write_torznab_attr(&mut writer, "tvdbid", &tvs)?;
        }

        let dl_vol = format!("{}", cand.download_volume_factor);
        let ul_vol = format!("{}", cand.upload_volume_factor);
        write_torznab_attr(&mut writer, "downloadvolumefactor", &dl_vol)?;
        write_torznab_attr(&mut writer, "uploadvolumefactor", &ul_vol)?;

        if let Some(goals) = seed_goals_by_indexer.get(&cand.indexer_id) {
            if let Some(ratio) = goals.seed_ratio {
                let rs = format!("{ratio:.2}");
                write_torznab_attr(&mut writer, "minimumratio", &rs)?;
            }
            if let Some(mins) = goals.seed_time_mins {
                let secs = mins.saturating_mul(60).to_string();
                write_torznab_attr(&mut writer, "minimumseedtime", &secs)?;
            }
        }

        writer
            .write_event(Event::End(BytesEnd::new("item")))
            .map_err(|e| MonarrError::Internal(e.to_string()))?;
    }

    writer
        .write_event(Event::End(BytesEnd::new("channel")))
        .map_err(|e| MonarrError::Internal(e.to_string()))?;
    writer
        .write_event(Event::End(BytesEnd::new("rss")))
        .map_err(|e| MonarrError::Internal(e.to_string()))?;

    Ok(String::from_utf8(writer.into_inner().into_inner()).unwrap_or_default())
}

/// Torznab/Newznab service facade bound to an `IndexerHub`.
#[derive(Clone)]
pub struct TorznabService {
    hub: IndexerHub,
}

impl TorznabService {
    pub fn new(hub: IndexerHub) -> Self {
        Self { hub }
    }

    pub async fn handle_api_request(
        &self,
        indexer_id: &str,
        req: &TorznabApiRequest,
        download_prefix: &str,
        apikey_for_links: Option<&str>,
    ) -> TorznabProxyResponse {
        self.handle_api_request_with_walk(indexer_id, req, download_prefix, apikey_for_links, None)
            .await
    }

    pub async fn handle_api_request_with_walk(
        &self,
        indexer_id: &str,
        req: &TorznabApiRequest,
        download_prefix: &str,
        apikey_for_links: Option<&str>,
        walk_id: Option<&str>,
    ) -> TorznabProxyResponse {
        let Some(func) = req.t.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
            return TorznabProxyResponse::error(400, 200, "Missing required parameter 't'", None);
        };
        let func_l = func.to_ascii_lowercase();
        if func_l != "caps" {
            self.hub.hydrate_provider_quotas_if_needed().await;
        }
        // Validate extra protocol params upfront so unsupported consumer filters are held explicitly.
        let mut alias_rageid: Option<u64> = None;
        if func_l != "caps" {
            for (raw_k, raw_v) in &req.extra_params {
                let key = raw_k.trim().to_ascii_lowercase();
                if key.is_empty() {
                    continue;
                }
                match key.as_str() {
                    "o" => {
                        let fmt = raw_v.trim().to_ascii_lowercase();
                        if !fmt.is_empty() && fmt != "xml" {
                            return TorznabProxyResponse::error(
                                400,
                                202,
                                &format!("Unsupported Torznab output format '{raw_v}'"),
                                None,
                            );
                        }
                    }
                    "attrs" => {}
                    "rageid" => {
                        let trimmed = raw_v.trim();
                        if !trimmed.is_empty() {
                            let parsed = trimmed.parse::<u64>().ok().filter(|n| *n > 0);
                            let Some(id_num) = parsed else {
                                return TorznabProxyResponse::error(
                                    400,
                                    201,
                                    "Invalid 'rageid' parameter",
                                    None,
                                );
                            };
                            if let Some(existing) = req.rid {
                                if existing != id_num {
                                    return TorznabProxyResponse::error(
                                        400,
                                        201,
                                        "Conflicting 'rid' and 'rageid' parameters",
                                        None,
                                    );
                                }
                            }
                            alias_rageid = Some(id_num);
                        }
                    }
                    _ => {
                        return TorznabProxyResponse::error(
                            400,
                            202,
                            &format!("Unsupported Torznab parameter '{raw_k}'"),
                            None,
                        );
                    }
                }
            }
        }
        // A selector is evaluated once against enabled providers. Empty
        // matches must never turn into an unrestricted SearchQuery.
        let aggregate;
        let mut resolved_single_id: Option<String> = None;
        let mut scopes = HashMap::new();
        let mut schemes = Vec::new();
        let mut cats = Vec::new();
        let mut kinds = Vec::new();
        let mut seed_goals = HashMap::new();
        let mut target_name = "Monarr All Indexers".to_owned();
        let revision = {
            let guard = self.hub.indexers.read().await;
            let routes = self.hub.resources.read().unwrap_or_else(|e| e.into_inner());
            let mut matches = guard
                .iter()
                .filter(|m| m.cfg.enabled && m.searchable)
                .collect::<Vec<_>>();
            let exact = guard.iter().any(|m| m.cfg.id == indexer_id);
            let filter = !exact
                && (indexer_id.contains(':')
                    || indexer_id.contains(',')
                    || indexer_id.contains('+')
                    || indexer_id.starts_with('!'));
            aggregate = filter || (!exact && indexer_id.eq_ignore_ascii_case("all"));
            if filter {
                target_name = "Monarr Filtered Indexers".into();
                if indexer_id.len() > 512 {
                    return TorznabProxyResponse::error(400, 201, "Invalid indexer filter", None);
                }
                let known_ids: HashSet<String> = guard
                    .iter()
                    .flat_map(|m| {
                        [
                            m.cfg.id.to_ascii_lowercase(),
                            prowlarr_stable_id(&m.cfg.id).to_string(),
                        ]
                    })
                    .collect();
                let expression = indexer_id.to_ascii_lowercase();
                let branches = match parse_filter(&expression, &routes, &known_ids) {
                    Ok(branches) => branches,
                    Err(message) => return TorznabProxyResponse::error(400, 201, message, None),
                };
                let now = Instant::now();
                matches.retain(|m| matches_filter(m, &routes, &branches, now));
            } else if !aggregate {
                if exact {
                    matches.retain(|m| m.cfg.id == indexer_id);
                } else {
                    let numeric_id = indexer_id.parse::<i64>().ok().filter(|n| *n > 0);
                    matches.retain(|m| {
                        m.cfg.id.eq_ignore_ascii_case(indexer_id)
                            || numeric_id.is_some_and(|n| prowlarr_stable_id(&m.cfg.id) == n)
                    });
                    if matches.len() > 1 {
                        return TorznabProxyResponse::error(
                            409,
                            203,
                            "Ambiguous provider identity",
                            None,
                        );
                    }
                }
                if let Some(m) = matches.first() {
                    target_name = m.cfg.name.clone();
                    resolved_single_id = Some(m.cfg.id.clone());
                }
            }
            if matches.is_empty() && (filter || !aggregate) {
                return TorznabProxyResponse::error(404, 203, "No matching indexer", None);
            }
            for m in matches {
                let scope = DownloadScope {
                    revision: routes.revision,
                    client: Arc::downgrade(&m.client),
                };
                if scopes.insert(m.cfg.id.clone(), scope).is_some() {
                    return TorznabProxyResponse::error(
                        409,
                        203,
                        "Ambiguous provider identity",
                        None,
                    );
                }
                for scheme in &m.capabilities.supported_id_schemes {
                    if !schemes.contains(scheme) {
                        schemes.push(scheme.clone());
                    }
                }
                let item_kinds = if !m.capabilities.supported_kinds.is_empty() {
                    m.capabilities.supported_kinds.clone()
                } else {
                    crate::infer_supported_kinds(&m.cfg.categories)
                };
                for k in item_kinds {
                    if !kinds.contains(&k) {
                        kinds.push(k);
                    }
                }
                for &category in &m.cfg.categories {
                    if !cats.contains(&category) {
                        cats.push(category);
                    }
                }
                seed_goals.insert(
                    m.cfg.id.clone(),
                    IndexerSeedGoals {
                        seed_ratio: m.cfg.seed_ratio,
                        seed_time_mins: m.cfg.seed_time_mins,
                    },
                );
            }
            routes.revision
        };
        let stale =
            || TorznabProxyResponse::error(503, 500, "Reload provider configuration", Some(30));
        if self.hub.db.ensure_indexer_revision(revision).await.is_err() {
            return stale();
        }

        // Enrich seed goals from native_indexers 0029 columns if present.
        if let Ok(native_map) = crate::telemetry::list_native_indexer_telemetry(&self.hub.db).await
        {
            for (id, nt) in native_map {
                let Some(entry) = seed_goals.get_mut(&id) else {
                    continue;
                };
                if entry.seed_ratio.is_none() {
                    entry.seed_ratio = nt.seed_ratio;
                }
                if entry.seed_time_mins.is_none() {
                    entry.seed_time_mins = nt.seed_time_mins;
                }
            }
        }

        if func_l == "caps" {
            return match render_caps_xml_with_kinds(
                &target_name,
                &schemes,
                &cats,
                &kinds,
                !scopes.is_empty(),
            ) {
                Ok(xml) => TorznabProxyResponse::ok_xml(xml),
                Err(e) => TorznabProxyResponse::error(500, 500, &e.to_string(), None),
            };
        }

        let media_kind = match func_l.as_str() {
            "search" => None,
            "tvsearch" | "tv-search" => Some(MediaKind::Tv),
            "movie" | "moviesearch" | "movie-search" => Some(MediaKind::Movie),
            "music" | "musicsearch" | "music-search" => Some(MediaKind::Music),
            "book" | "booksearch" | "book-search" => Some(MediaKind::Book),
            _ => {
                return TorznabProxyResponse::error(
                    400,
                    202,
                    &format!("Unsupported Torznab function '{func}'"),
                    None,
                );
            }
        };

        let req_cats = match req.cat.as_deref().filter(|s| !s.trim().is_empty()) {
            Some(raw) => match raw
                .split(',')
                .map(|s| {
                    s.trim()
                        .parse::<u32>()
                        .ok()
                        .filter(|n| *n > 0 && !(6000..7000).contains(n))
                })
                .collect::<Option<Vec<_>>>()
            {
                Some(categories) => categories,
                None => return TorznabProxyResponse::error(400, 201, "Invalid categories", None),
            },
            None => Vec::new(),
        };
        let limit = req.limit.unwrap_or(100).clamp(1, MAX_TORZNAB_ITEMS);
        let offset = req.offset.unwrap_or(0);
        let imdb_norm = req
            .imdbid
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| {
                if s.starts_with("tt") {
                    s.to_string()
                } else {
                    format!("tt{s}")
                }
            });
        let effective_rid = req.rid.or(alias_rageid);

        if !scopes.is_empty() {
            if let Some(mk) = media_kind {
                if !kinds.is_empty() && !kinds.contains(&mk) {
                    return TorznabProxyResponse::error(
                        400,
                        202,
                        &format!("Unsupported Torznab mode '{func}' for selected provider(s)"),
                        None,
                    );
                }
            }
            if !req_cats.is_empty()
                && !cats.is_empty()
                && !req_cats.iter().any(|qc| {
                    cats.iter().any(|pc| {
                        *qc == *pc
                            || (*qc % 1000 == 0 && *pc / 1000 == *qc / 1000)
                            || (*pc % 1000 == 0 && *qc / 1000 == *pc / 1000)
                    })
                })
            {
                return TorznabProxyResponse::error(
                    400,
                    202,
                    "Requested categories are unsupported by selected provider(s)",
                    None,
                );
            }
            if effective_rid.is_some() && !schemes.contains(&ExternalIdScheme::TvMaze) {
                return TorznabProxyResponse::error(
                    400,
                    202,
                    "Unsupported parameter 'rid' for selected provider(s)",
                    None,
                );
            }
            if !schemes.is_empty() {
                if req.tvdbid.is_some() && !schemes.contains(&ExternalIdScheme::Tvdb) {
                    return TorznabProxyResponse::error(
                        400,
                        202,
                        "Unsupported parameter 'tvdbid' for selected provider(s)",
                        None,
                    );
                }
                if req.tmdbid.is_some() && !schemes.contains(&ExternalIdScheme::Tmdb) {
                    return TorznabProxyResponse::error(
                        400,
                        202,
                        "Unsupported parameter 'tmdbid' for selected provider(s)",
                        None,
                    );
                }
                if imdb_norm.is_some() && !schemes.contains(&ExternalIdScheme::Imdb) {
                    return TorznabProxyResponse::error(
                        400,
                        202,
                        "Unsupported parameter 'imdbid' for selected provider(s)",
                        None,
                    );
                }
            }
        }

        let text_q = req
            .q
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);

        let is_rss_poll = text_q.is_none()
            && imdb_norm.is_none()
            && req.tmdbid.is_none()
            && req.tvdbid.is_none()
            && effective_rid.is_none()
            && req.season.is_none()
            && req.ep.is_none();

        let mut query = SearchQuery {
            text: text_q,
            kind: media_kind,
            imdb_id: imdb_norm,
            tmdb_id: req.tmdbid,
            tvdb_id: req.tvdbid,
            season: req.season,
            episode: req.ep,
            categories: req_cats,
            indexer_ids: scopes.keys().cloned().collect(),
            limit: Some(MAX_TORZNAB_ITEMS),
            year: req.year,
            air_date: None,
            absolute_episode: None,
            season_pack: None,
        };

        query.indexer_ids.sort_unstable();
        let clients = scopes
            .iter()
            .map(|(id, s)| (id.clone(), s.client.clone()))
            .collect();
        let scope = (
            "torznab",
            indexer_id,
            download_prefix,
            apikey_for_links,
            &req.apikey,
            revision,
            &query,
        );
        let page = offset..offset.saturating_add(limit);
        let report = self
            .hub
            .pages
            .report(scope, walk_id, &page, &clients, async {
                if scopes.is_empty() {
                    return crate::FanoutSearchReport {
                        results: vec![],
                        queried_indexers: vec![],
                        errors: Default::default(),
                    };
                }
                let effective_id = resolved_single_id.as_deref().unwrap_or(indexer_id);
                // Only generic single-provider RSS has the same scope as the ring.
                let cached = if is_rss_poll
                    && !aggregate
                    && query.kind.is_none()
                    && query.categories.is_empty()
                {
                    let since = Utc::now() - ChronoDuration::seconds(RSS_CACHE_FRESH_SECS);
                    self.hub.rss_ring.recent_for_client(
                        effective_id,
                        since,
                        &scopes[effective_id].client,
                    )
                } else {
                    Vec::new()
                };
                let mut report = if cached.is_empty() {
                    let intent = if is_rss_poll {
                        IndexerSearchIntent::RssSync
                    } else {
                        IndexerSearchIntent::Interactive
                    };
                    self.hub
                        .search_in_scope(
                            &query,
                            intent,
                            Some((revision, &clients)),
                            tokio_util::sync::CancellationToken::new(),
                        )
                        .await
                } else {
                    crate::FanoutSearchReport {
                        results: cached,
                        queried_indexers: vec![effective_id.into()],
                        errors: Default::default(),
                    }
                };
                // Count only visible rows when deciding whether a page is final.
                if !query.categories.is_empty() {
                    report.results.retain(|c| {
                        c.categories.is_empty()
                            || c.categories.iter().any(|cc| {
                                query.categories.iter().any(|qc| {
                                    *qc == *cc || (*qc % 1000 == 0 && *cc / 1000 == *qc / 1000)
                                })
                            })
                    });
                }
                report.results.sort_by(|a, b| {
                    b.published_at
                        .cmp(&a.published_at)
                        .then_with(|| (&a.indexer_id, &a.id).cmp(&(&b.indexer_id, &b.id)))
                });
                report
            })
            .await;
        let report = match report {
            Ok(report) => report,
            Err(MonarrError::Parse(_)) => {
                return TorznabProxyResponse::error(400, 201, "Invalid search walk ID", None)
            }
            Err(_) => {
                return TorznabProxyResponse::error(
                    409,
                    203,
                    "Search walk expired or changed",
                    None,
                )
            }
        };
        let effective_id = resolved_single_id.as_deref().unwrap_or(indexer_id);
        if let Some(resp) = Self::check_fanout_errors(aggregate, effective_id, &report) {
            return resp;
        }
        let total = report.results.len();
        let sliced: Vec<ReleaseCandidate> = report
            .results
            .into_iter()
            .skip(offset)
            .take(limit)
            .collect();

        if self.hub.db.ensure_indexer_revision(revision).await.is_err()
            || !self
                .hub
                .page_clients_current(&clients, revision, &query)
                .await
        {
            return stale();
        }
        match render_scoped_rss(
            &target_name,
            &sliced,
            offset,
            total,
            &self.hub.torznab_tokens,
            download_prefix,
            apikey_for_links,
            &seed_goals,
            Some(&scopes),
        ) {
            Ok(xml) => TorznabProxyResponse::ok_rss(xml),
            Err(e) => TorznabProxyResponse::error(500, 500, &e.to_string(), None),
        }
    }

    fn check_fanout_errors(
        is_all: bool,
        indexer_id: &str,
        report: &crate::FanoutSearchReport,
    ) -> Option<TorznabProxyResponse> {
        if !report.results.is_empty() {
            return None;
        }
        if is_all {
            return (!report.errors.is_empty()
                && report
                    .queried_indexers
                    .iter()
                    .all(|id| report.errors.contains_key(id)))
            .then(|| TorznabProxyResponse::error(503, 500, "All providers unavailable", Some(60)));
        }
        let err = report
            .errors
            .get(indexer_id)
            .or_else(|| report.errors.get("policy"))?;
        let low = err.to_ascii_lowercase();
        if low.contains("hourly quota exhausted")
            || low.contains("rate limited")
            || low.contains("circuit open")
        {
            Some(TorznabProxyResponse::error(
                429,
                429,
                "Provider rate limited",
                Some(60),
            ))
        } else if report.errors.contains_key("policy") && !report.errors.contains_key(indexer_id) {
            Some(TorznabProxyResponse::error(400, 202, err, None))
        } else {
            Some(TorznabProxyResponse::error(
                502,
                500,
                "Provider unavailable",
                None,
            ))
        }
    }

    pub async fn handle_download_request(
        &self,
        indexer_id: &str,
        token: &str,
    ) -> Result<DownloadedReleasePayload> {
        let entry = self
            .hub
            .torznab_tokens
            .take_or_peek(token, indexer_id)
            .ok_or_else(|| {
                MonarrError::NotFound("Torznab download token expired or unknown".to_string())
            })?;
        let payload = self
            .hub
            .download_bound_release_payload(
                TorrentDownloadRequest {
                    indexer_id: Some(&entry.indexer_id),
                    url: entry.download_url.expose_secret(),
                    max_bytes: DEFAULT_MAX_TORRENT_BYTES,
                    intent: IndexerSearchIntent::Interactive,
                    extra_headers: &[],
                    timeout_override: None,
                },
                entry.scope.as_ref(),
            )
            .await?;
        normalize_download(&entry, payload)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn torznab_jackett_filters_keep_provider_and_download_scope() -> Result<()> {
        use axum::{routing::get, Router};
        use monarr_core::{
            config::{IndexerConfig, IndexerKind},
            EventBus, IndexerResource, IndexerResourceAction, SecretVault,
        };
        use serde_json::json;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let calls = Arc::new(AtomicUsize::new(0));
        let upstream = calls.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        let feed = format!(
            r#"<rss><channel><item><title>Sample Release</title><guid>sample</guid><enclosure url="{base}/download?apikey=upstream-secret" length="70"/></item></channel></rss>"#
        );
        let router = Router::new()
            .route(
                "/api",
                get(move || {
                    upstream.fetch_add(1, Ordering::Relaxed);
                    let body = feed.clone();
                    async move { body }
                }),
            )
            .route("/download", get(|| async { "<nzb><file/></nzb>" }));
        let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let db = monarr_db::Database::open_in_memory()?;
        let hub = IndexerHub::from_configs(&[], db.clone(), EventBus::default())?;
        let vault = SecretVault::from_raw_key([8; 32]);
        let config = |id: &str, cat| IndexerConfig {
            id: id.into(),
            name: id.into(),
            url: format!("{base}/api"),
            kind: IndexerKind::Newznab,
            categories: vec![cat],
            burst: 20,
            requests_per_minute: 120,
            ..Default::default()
        };
        for (id, cat, privacy) in [("tv", 5040, "public"), ("movie", 2040, "private")] {
            hub.upsert_runtime_indexer_with_meta(
                config(id, cat),
                "fixture",
                Some(privacy.into()),
                None,
            )
            .await;
        }
        hub.indexer_resource(
            &vault,
            IndexerResource::Tag,
            IndexerResourceAction::Create(json!({"label":"series","indexerIds":["tv"]})),
        )
        .await?;
        let api = hub.torznab_service();
        let selector = "tag:series+!type:private";
        let req = |kind: &str| TorznabApiRequest {
            t: Some(kind.into()),
            ..Default::default()
        };
        let caps = api
            .handle_api_request(selector, &req("caps"), "", None)
            .await;
        assert_eq!(caps.status_code, 200);
        assert!(caps.body.contains("5040"));
        assert!(!caps.body.contains("2040"));
        for (clause, status) in [
            ("tag:series+type:private", 404),
            ("!tag:missing", 400),
            ("lang:en", 404),
            ("!lang:en", 404),
            ("test:passed", 404),
            ("!test:failed", 404),
            ("tag:series,!lang:", 400),
            ("tag:series,!status:offline", 400),
            ("tag:series,lang:en+bad:upstream-secret", 400),
            ("tag:series,!test:ok", 400),
            ("tag:series,!tag:missing", 400),
            ("tag:series,", 400),
            ("tag:series,,type:private", 400),
            ("tag:series+", 400),
        ] {
            let refused = api
                .handle_api_request(clause, &req("search"), "", None)
                .await;
            assert_eq!(refused.status_code, status, "{clause}");
            assert!(!refused.body.contains("upstream-secret"));
        }
        let mut wrong = req("search");
        wrong.cat = Some("2000".into());
        let page = api.handle_api_request(selector, &wrong, "", None).await;
        assert!(!page.body.contains("<item>"));
        assert_eq!(calls.load(Ordering::Relaxed), 0);
        let page = api
            .handle_api_request(selector, &req("search"), "", None)
            .await;
        assert_eq!(page.status_code, 200);
        assert!(page.body.contains("/torznab/tv/download"));
        assert!(!page.body.contains("upstream-secret"));
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        let token = &page.body.split_once("token=").unwrap().1[..32];
        api.handle_download_request("tv", token).await?;
        // A second independent writer changes the database before this hub refreshes.
        db.indexer_resource(
            &vault,
            IndexerResource::Tag,
            IndexerResourceAction::Create(json!({"label":"edited"})),
        )
        .await?;
        assert!(api.handle_download_request("tv", token).await.is_err());
        assert_eq!(
            api.handle_api_request(selector, &req("caps"), "", None)
                .await
                .status_code,
            503
        );
        hub.indexer_resource(&vault, IndexerResource::Tag, IndexerResourceAction::List)
            .await?;
        let cached = api.handle_api_request("tv", &req("search"), "", None).await;
        let next = &cached.body.split_once("token=").unwrap().1[..32];
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        hub.upsert_runtime_indexer_with_meta(
            config("tv", 5040),
            "fixture",
            Some("public".into()),
            None,
        )
        .await;
        assert!(api.handle_download_request("tv", next).await.is_err());
        assert_eq!(
            api.handle_api_request("tv", &req("search"), "", None)
                .await
                .status_code,
            200
        );
        assert_eq!(calls.load(Ordering::Relaxed), 2);
        task.abort();
        Ok(())
    }

    #[tokio::test]
    async fn torznab_jackett_filters_combine_language_last_test_and_recent_status() -> Result<()> {
        use axum::{extract::Path, routing::get, Router};
        use monarr_core::{
            config::{IndexerConfig, IndexerKind},
            EventBus, IndexerResource, IndexerResourceAction, SecretVault,
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        let feed = format!(
            r#"<rss><channel><item><title>Example</title><guid>one</guid><enclosure url="{base}/file?apikey=download-secret" length="100"/></item></channel></rss>"#
        );
        let calls = Arc::new(Mutex::new(Vec::new()));
        let seen = calls.clone();
        let app = Router::new().route(
            "/{id}",
            get(
                move |Path(id): Path<String>,
                      axum::extract::Query(params): axum::extract::Query<
                    HashMap<String, String>,
                >| {
                    let probe = params.get("t").is_some_and(|t| t == "caps");
                    let failed = (id == "movie") == probe;
                    seen.lock().unwrap().push(id);
                    let body = feed.clone();
                    async move {
                        if failed {
                            (
                                axum::http::StatusCode::BAD_GATEWAY,
                                "remote-secret".to_owned(),
                            )
                        } else {
                            (axum::http::StatusCode::OK, body)
                        }
                    }
                },
            ),
        );
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let db = monarr_db::Database::open_in_memory()?;
        let config = |id: &str, category: u32, language: &str| IndexerConfig {
            id: id.into(),
            name: id.into(),
            url: format!("{base}/{id}"),
            kind: IndexerKind::Newznab,
            categories: vec![category],
            api_key: Some(SecretString::new("api-secret")),
            extra_params: [("indexer_language".to_owned(), language.to_owned())].into(),
            ..Default::default()
        };
        let tv = config("tv", 5040, "en-US");
        let movie = config("movie", 2040, "es-ES");
        let mut card = config("card", 3010, "en-US");
        card.extra_params.insert(
            "cardigann_yaml".into(),
            "id: card\nname: Fixture\nlanguage: fr-FR\nsearch:\n  rows:\n    selector: tr".into(),
        );
        let mut disabled = config("disabled", 7020, "en-US");
        disabled.enabled = false;
        let hub = IndexerHub::from_configs(&[card, disabled], db.clone(), EventBus::default())?;
        for (cfg, privacy) in [(&tv, "semiPublic"), (&movie, "private")] {
            hub.upsert_runtime_indexer_with_meta(
                cfg.clone(),
                "fixture",
                Some(privacy.into()),
                None,
            )
            .await;
        }
        hub.indexer_resource(
            &SecretVault::from_raw_key([8; 32]),
            IndexerResource::Tag,
            IndexerResourceAction::Create(
                serde_json::json!({"label":"cinema","indexerIds":["movie"]}),
            ),
        )
        .await?;
        let api = hub.torznab_service();
        let check = async |selector: &str, categories: &[u32]| {
            let req = TorznabApiRequest {
                t: Some("caps".into()),
                ..Default::default()
            };
            let response = api.handle_api_request(selector, &req, "", None).await;
            assert_eq!(
                response.status_code,
                if categories.is_empty() { 404 } else { 200 },
                "{selector}"
            );
            assert!(!response.body.contains("-secret"));
            for category in [5040, 2040, 3010, 7020] {
                assert_eq!(
                    response.body.contains(&format!("id=\"{category}\"")),
                    categories.contains(&category),
                    "{selector} category {category}"
                );
            }
        };
        check("tag:cinema,!type:private+LANG:EN", &[5040, 2040]).await;
        check("!lang:ES+!type:private", &[5040]).await;
        check("!!lang:FR-fR+status:unknown", &[3010]).await;
        check("lang:en-gb", &[]).await;
        check("!test:failed,!status:unknown", &[]).await;
        assert!(calls.lock().unwrap().is_empty());

        hub.test_indexer("tv").await?;
        assert!(hub.test_indexer("movie").await.is_err());
        check("test:PASSED+status:healthy+type:semi-public", &[5040]).await;
        check("TEST:failed+status:FAILING", &[2040]).await;
        check("!status:failing,test:passed", &[5040, 3010]).await;
        check("!test:passed", &[2040]).await;

        // The movie search succeeds after a failed probe. The TV search
        // fails after a successful probe. Neither changes the test verdict.
        let req = TorznabApiRequest {
            t: Some("search".into()),
            q: Some("Example".into()),
            ..Default::default()
        };
        let page = api
            .handle_api_request("lang:es+test:failed,tag:cinema", &req, "", None)
            .await;
        assert_eq!(page.status_code, 200);
        assert!(page.body.contains("/torznab/movie/download"));
        assert!(!page.body.contains("-secret"));
        let failure = api
            .handle_api_request("lang:en+test:passed", &req, "", None)
            .await;
        assert_eq!(failure.status_code, 503);
        assert!(!failure.body.contains("-secret"));
        assert_eq!(*calls.lock().unwrap(), ["tv", "movie", "movie", "tv"]);
        check("test:passed+status:failing", &[5040]).await;
        check("test:failed+status:healthy", &[2040]).await;

        let old = hub
            .indexers
            .read()
            .await
            .iter()
            .find(|m| m.cfg.id == "tv")
            .unwrap()
            .filter_observations
            .clone();
        old.0.lock().unwrap().valid_until = Some(Instant::now());
        check("status:unknown+test:passed", &[5040]).await;
        let mut replacement = tv.clone();
        replacement.api_key = Some(SecretString::new("rotated-secret"));
        hub.upsert_runtime_indexer_with_meta(replacement, "fixture", Some("public".into()), None)
            .await;
        old.record_probe(true); // A late reply to the superseded client.
        check("test:passed,lang:en+!status:unknown", &[]).await;
        check("lang:en+status:unknown", &[5040]).await;
        assert_eq!(calls.lock().unwrap().len(), 4);
        task.abort();
        Ok(())
    }

    #[tokio::test]
    async fn torznab_jackett_filters_resolve_cardigann_privacy_before_routing() -> Result<()> {
        use monarr_core::{
            config::IndexerConfig, EventBus, IndexerResource, IndexerResourceAction, SecretVault,
        };

        let config = |id: &str, category: u32, privacy: &str| {
            let yaml = format!(
                "id: {id}\nname: Fixture\nlanguage: fr-FR\ntype: {privacy}\nsearch:\n  rows:\n    selector: tr"
            );
            IndexerConfig {
                id: id.into(),
                name: id.into(),
                url: format!("http://127.0.0.1:9123/{id}"),
                categories: vec![category],
                extra_params: [("cardigann_yaml".to_owned(), yaml)].into(),
                ..Default::default()
            }
        };
        let hub = IndexerHub::from_configs(
            &[
                config("open", 2040, "public"),
                config("closed", 5040, "Private"),
                config("semi", 3010, "semi-public"),
                config("unknown", 7020, "unsupported"),
            ],
            monarr_db::Database::open_in_memory()?,
            EventBus::default(),
        )?;
        for (id, category, declared, configured) in [
            ("yaml-private", 2030, "private", "public"),
            ("config-private", 5030, "public", "private"),
        ] {
            let mut cfg = config(id, category, declared);
            cfg.ignore_env_proxy = Some(configured == "private");
            hub.upsert_runtime_indexer_with_meta(cfg, "fixture", Some(configured.into()), None)
                .await;
        }
        hub.indexer_resource(
            &SecretVault::from_raw_key([7; 32]),
            IndexerResource::Proxy,
            IndexerResourceAction::Create(serde_json::json!({
                "name":"shared", "implementation":"Http", "tags":[],
                "fields":[{"name":"host","value":"127.0.0.1"},{"name":"port","value":8123}]
            })),
        )
        .await?;
        {
            let providers = hub.indexers.read().await;
            let find = |id: &str| providers.iter().find(|m| m.cfg.id == id).unwrap();
            assert!(find("open").cfg.proxy_url.is_some());
            for id in ["closed", "yaml-private", "config-private"] {
                let provider = find(id);
                assert!(provider.cfg.proxy_url.is_none(), "{id}");
                assert!(crate::download::managed_requires_no_proxy(provider), "{id}");
            }
        }
        let api = hub.torznab_service();
        let req = TorznabApiRequest {
            t: Some("caps".into()),
            ..Default::default()
        };
        for (selector, expected) in [
            ("type:public", vec![2040]),
            ("lang:fr+type:private", vec![5040]),
            ("type:semi-public", vec![3010]),
            ("!type:private", vec![2040, 3010]),
            ("!type:public", vec![5040, 3010]),
        ] {
            let caps = api.handle_api_request(selector, &req, "", None).await;
            assert_eq!(caps.status_code, 200, "{selector}");
            for category in [2040, 5040, 3010, 7020, 2030, 5030] {
                assert_eq!(
                    caps.body.contains(&format!("id=\"{category}\"")),
                    expected.contains(&category),
                    "{selector} category {category}"
                );
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn torznab_download_uses_verified_protocol_for_missing_or_wrong_headers() {
        use axum::{body::Body, http::Response, routing::get, Router};
        use monarr_core::config::{IndexerConfig, IndexerKind};
        let app = Router::new()
            .route(
                "/bare",
                get(|| async {
                    Response::new(Body::from(
                        "\u{feff}<?xml version='1.0'?><!-- comment --><nzb></nzb>",
                    ))
                }),
            )
            .route(
                "/mislabeled",
                get(|| async {
                    Response::builder()
                        .header("content-type", "application/x-bittorrent")
                        .header("content-disposition", "attachment; filename=wrong.torrent")
                        .body(Body::from("<nzb><file/></nzb>"))
                        .unwrap()
                }),
            )
            .route(
                "/wrong.nzb",
                get(|| async {
                    Response::builder()
                        .header("content-type", "application/xml")
                        .header("content-disposition", "attachment; filename=wrong.nzb")
                        .body(Body::from("d4:infod1:ai1eee"))
                        .unwrap()
                }),
            )
            .route("/nested", get(|| async { "<error><nzb/></error>" }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let cfg = IndexerConfig {
            id: "source".into(),
            name: "Source".into(),
            kind: IndexerKind::Newznab,
            url: base.clone(),
            requests_per_minute: 120,
            burst: 20,
            ..Default::default()
        };
        let hub = IndexerHub::from_configs(
            &[cfg],
            monarr_db::Database::open_in_memory().unwrap(),
            monarr_core::EventBus::default(),
        )
        .unwrap();
        hub.set_torznab_proxy_enabled(true);
        let svc = hub.torznab_service();
        for (path, protocol, mime, name) in [
            ("bare", "usenet", "application/x-nzb", "release.nzb"),
            ("mislabeled", "nzb", "application/x-nzb", "release.nzb"),
            (
                "wrong.nzb",
                "torrent",
                "application/x-bittorrent",
                "release.torrent",
            ),
        ] {
            let token =
                hub.torznab_tokens
                    .issue("source", &format!("{base}/{path}"), "title", protocol);
            let result = svc.handle_download_request("source", &token).await.unwrap();
            assert_eq!(result.content_type.as_deref(), Some(mime));
            assert_eq!(result.filename.as_deref(), Some(name));
        }
        for path in ["wrong.nzb", "nested"] {
            let token =
                hub.torznab_tokens
                    .issue("source", &format!("{base}/{path}"), "title", "usenet");
            assert!(svc.handle_download_request("source", &token).await.is_err());
        }
        task.abort();
    }

    #[test]
    fn caps_xml_and_error_xml_render_validly_and_constant_time_auth() {
        assert!(validate_torznab_api_key(
            Some("secret-key"),
            Some("secret-key")
        ));
        assert!(!validate_torznab_api_key(
            Some("wrong-key"),
            Some("secret-key")
        ));
        assert!(!validate_torznab_api_key(None, Some("secret-key")));
        assert!(!validate_torznab_api_key(None, None));
        assert!(!validate_torznab_api_key(Some("secret-key"), None));
        assert!(!validate_torznab_api_key(Some(""), Some("")));
        assert!(!validate_torznab_api_key(Some("secret-key"), Some("   ")));

        let caps = render_caps_xml(
            "Monarr Test",
            &[ExternalIdScheme::Tvdb, ExternalIdScheme::Imdb],
            &[2000, 5000, 5040],
        )
        .unwrap();
        assert!(caps.contains("supportedParams=\"q,season,ep,tvdbid,imdbid\""));
        assert!(caps.contains("<category id=\"2000\" name=\"Movies\">"));
        assert!(caps.contains("<subcat id=\"5040\" name=\"TV/HD\"/>"));

        let err = render_error_xml(100, "Incorrect user credentials");
        assert!(err.contains("code=\"100\""));
    }

    #[test]
    fn torznab_empty_key_fails_closed() {
        assert!(!validate_torznab_api_key(None, None));
        assert!(!validate_torznab_api_key(Some("anything"), None));
        assert!(!validate_torznab_api_key(None, Some("")));
        assert!(!validate_torznab_api_key(Some(""), Some("")));
        assert!(!validate_torznab_api_key(Some("   "), Some("   ")));
        assert!(!validate_torznab_api_key(Some("anything"), Some("  ")));
    }

    #[test]
    fn search_rss_redacts_passkeys_via_opaque_tokens_and_emits_torznab_attrs() {
        let tokens = TorznabDownloadTokenCache::new();
        let mut extra = std::collections::BTreeMap::new();
        extra.insert("grabs".into(), "77".into());
        let cand = ReleaseCandidate {
            id: "42".into(),
            indexer_id: "gazelle-red".into(),
            indexer_name: "RED".into(),
            title: "Artist - Album [FLAC]".into(),
            download_url: "https://red.example/ajax.php?action=download&id=42&authkey=SECRET_AUTH&torrent_pass=SECRET_PASS".into(),
            info_hash: Some("0123456789abcdef0123456789abcdef01234567".into()),
            size_bytes: 512_000_000,
            seeders: Some(15),
            leechers: Some(3),
            is_freeleech: true,
            download_volume_factor: 0.0,
            upload_volume_factor: 1.0,
            published_at: Some(Utc::now()),
            categories: vec![3040],
            imdb_id: Some("tt15239678".into()),
            tmdb_id: Some(693134),
            tvdb_id: Some(12345),
            protocol: "torrent".into(),
            extra,
        };
        let mut goals = HashMap::new();
        goals.insert(
            "gazelle-red".into(),
            IndexerSeedGoals {
                seed_ratio: Some(1.5),
                seed_time_mins: Some(2880),
            },
        );
        let xml = render_search_rss_xml(
            "RED",
            &[cand],
            &tokens,
            "http://127.0.0.1:7878",
            Some("monarr-key"),
            &goals,
        )
        .unwrap();

        assert!(!xml.contains("SECRET_AUTH"));
        assert!(!xml.contains("SECRET_PASS"));
        assert!(xml.contains("/torznab/gazelle-red/download?token="));
        assert!(xml.contains("name=\"seeders\" value=\"15\""));
        assert!(xml.contains("name=\"peers\" value=\"18\""));
        assert!(xml.contains("name=\"grabs\" value=\"77\""));
        assert!(xml.contains("name=\"imdbid\" value=\"15239678\""));
        assert!(xml.contains("name=\"tmdbid\" value=\"693134\""));
        assert!(xml.contains("name=\"tvdbid\" value=\"12345\""));
        assert!(xml.contains("name=\"minimumratio\" value=\"1.50\""));
        assert!(xml.contains("name=\"minimumseedtime\" value=\"172800\""));
    }

    #[tokio::test]
    async fn torznab_all_scoped_aggregation_handles_failures_caps_and_cache_replay() -> Result<()> {
        use axum::{extract::Path, http::StatusCode, routing::get, Router};
        use monarr_core::{
            config::{IndexerConfig, IndexerKind},
            EventBus,
        };
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        let torz_hits = Arc::new(AtomicUsize::new(0));
        let nzb_hits = Arc::new(AtomicUsize::new(0));
        let excluded_hits = Arc::new(AtomicUsize::new(0));
        let fail_torz = Arc::new(AtomicBool::new(false));
        let fail_nzb = Arc::new(AtomicBool::new(false));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        let origin = base.clone();
        let torz_c = torz_hits.clone();
        let nzb_c = nzb_hits.clone();
        let excl_c = excluded_hits.clone();
        let torz_f = fail_torz.clone();
        let nzb_f = fail_nzb.clone();

        let app = Router::new().route(
            "/{id}/api",
            get(move |Path(id): Path<String>| {
                let origin = origin.clone();
                let torz_c = torz_c.clone();
                let nzb_c = nzb_c.clone();
                let excl_c = excl_c.clone();
                let torz_f = torz_f.clone();
                let nzb_f = nzb_f.clone();
                async move {
                    match id.as_str() {
                        "torz" => {
                            torz_c.fetch_add(1, Ordering::SeqCst);
                            if torz_f.load(Ordering::SeqCst) {
                                return (StatusCode::BAD_GATEWAY, "torz-secret-err".to_owned());
                            }
                            let body = format!(
                                r#"<rss><channel><item><title>Torz.Newest</title><guid>t1</guid><pubDate>Wed, 03 Jan 2024 00:00:00 +0000</pubDate><enclosure url="{origin}/dl/torz/1?apikey=torz-secret" length="100" type="application/x-bittorrent"/></item><item><title>Torz.Oldest</title><guid>t2</guid><pubDate>Mon, 01 Jan 2024 00:00:00 +0000</pubDate><enclosure url="{origin}/dl/torz/2?apikey=torz-secret" length="110" type="application/x-bittorrent"/></item></channel></rss>"#
                            );
                            (StatusCode::OK, body)
                        }
                        "nzb" => {
                            nzb_c.fetch_add(1, Ordering::SeqCst);
                            if nzb_f.load(Ordering::SeqCst) {
                                return (StatusCode::BAD_GATEWAY, "nzb-secret-err".to_owned());
                            }
                            let body = format!(
                                r#"<rss><channel><item><title>Nzb.Middle</title><guid>n1</guid><pubDate>Tue, 02 Jan 2024 00:00:00 +0000</pubDate><enclosure url="{origin}/dl/nzb/1?apikey=nzb-secret" length="200" type="application/x-nzb"/></item></channel></rss>"#
                            );
                            (StatusCode::OK, body)
                        }
                        _ => {
                            excl_c.fetch_add(1, Ordering::SeqCst);
                            let body = format!(
                                r#"<rss><channel><item><title>Excluded.Leak</title><guid>x1</guid><pubDate>Thu, 04 Jan 2024 00:00:00 +0000</pubDate><enclosure url="{origin}/dl/excl/1?apikey=excl-secret" length="300"/></item></channel></rss>"#
                            );
                            (StatusCode::OK, body)
                        }
                    }
                }
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let db = monarr_db::Database::open_in_memory()?;
        let hub = IndexerHub::from_configs(&[], db.clone(), EventBus::default())?;
        let api = hub.torznab_service();

        let caps_req = TorznabApiRequest {
            t: Some("caps".into()),
            ..Default::default()
        };
        let search_req = TorznabApiRequest {
            t: Some("search".into()),
            q: Some("Release".into()),
            limit: Some(2),
            offset: Some(0),
            apikey: Some("client-scope-key".into()),
            ..Default::default()
        };

        // Empty principal: /all caps must not advertise fallback IDs or categories, and /all search returns 200 empty.
        let empty_caps = api.handle_api_request("all", &caps_req, "", None).await;
        assert_eq!(empty_caps.status_code, 200);
        assert_eq!(empty_caps.retry_after_secs, None);
        assert!(!empty_caps.body.contains("tvdbid"));
        assert!(!empty_caps.body.contains("imdbid"));
        assert!(!empty_caps.body.contains("tmdbid"));
        assert!(!empty_caps.body.contains("rid"));
        assert!(!empty_caps.body.contains("<category "));

        let empty_search = api
            .handle_api_request_with_walk("all", &search_req, "", None, Some("empty_all"))
            .await;
        assert_eq!(empty_search.status_code, 200);
        assert_eq!(empty_search.retry_after_secs, None);
        assert_eq!(empty_search.body.matches("<item>").count(), 0);

        // Register mixed Torznab/Newznab authorized providers and excluded providers.
        let make_cfg = |id: &str, kind: IndexerKind, enabled: bool, cat: u32| IndexerConfig {
            id: id.into(),
            name: id.into(),
            url: format!("{base}/{id}/api"),
            kind,
            enabled,
            categories: vec![cat],
            burst: 20,
            requests_per_minute: 120,
            max_queries_per_hour: Some(5),
            interactive_reserve: Some(0),
            api_key: Some(SecretString::new(format!("{id}-secret"))),
            ..Default::default()
        };
        hub.upsert_runtime_indexer(make_cfg("torz", IndexerKind::Torznab, true, 5040))
            .await;
        hub.upsert_runtime_indexer(make_cfg("nzb", IndexerKind::Newznab, true, 2040))
            .await;
        hub.upsert_runtime_indexer(make_cfg("disabled-prov", IndexerKind::Torznab, false, 3040))
            .await;
        hub.upsert_runtime_indexer(make_cfg(
            "unsearchable-prov",
            IndexerKind::Newznab,
            true,
            7020,
        ))
        .await;
        {
            let mut providers = hub.indexers.write().await;
            for m in providers.iter_mut() {
                match m.cfg.id.as_str() {
                    "torz" => {
                        m.capabilities.supported_id_schemes = vec![ExternalIdScheme::Tvdb];
                    }
                    "nzb" => {
                        m.capabilities.supported_id_schemes = vec![ExternalIdScheme::Imdb];
                    }
                    "disabled-prov" => {
                        m.capabilities.supported_id_schemes = vec![ExternalIdScheme::Tmdb];
                    }
                    "unsearchable-prov" => {
                        m.searchable = false;
                        m.capabilities.supported_id_schemes = vec![ExternalIdScheme::TvMaze];
                    }
                    _ => {}
                }
            }
        }

        // Authorized-only caps union: includes Torznab (tvdbid, 5040) + Newznab (imdbid, 2040),
        // without leaking excluded providers' schemes (tmdbid, rid) or categories (3040, 7020).
        let caps = api.handle_api_request("all", &caps_req, "", None).await;
        assert_eq!(caps.status_code, 200);
        assert_eq!(caps.retry_after_secs, None);
        assert!(caps.body.contains("tvdbid"));
        assert!(caps.body.contains("imdbid"));
        assert!(!caps.body.contains("tmdbid"));
        assert!(!caps.body.contains("rid"));
        assert!(caps.body.contains("id=\"5040\""));
        assert!(caps.body.contains("id=\"2040\""));
        assert!(!caps.body.contains("id=\"3040\""));
        assert!(!caps.body.contains("id=\"7020\""));
        assert!(!caps.body.contains("disabled-prov"));
        assert!(!caps.body.contains("unsearchable-prov"));
        assert!(!caps.body.contains("-secret"));

        // 1 of 2 failed -> 200 OK with surviving provider's results and no Retry-After.
        fail_nzb.store(true, Ordering::SeqCst);
        let partial = api.handle_api_request("all", &search_req, "", None).await;
        assert_eq!(partial.status_code, 200);
        assert_eq!(partial.retry_after_secs, None);
        assert!(partial.body.contains("/torznab/torz/download"));
        assert!(!partial.body.contains("/torznab/nzb/download"));
        assert!(!partial.body.contains("Excluded.Leak"));
        assert!(!partial.body.contains("-secret"));
        assert_eq!(excluded_hits.load(Ordering::SeqCst), 0);

        // All failed -> 503 with Retry-After: 60 and no secret leak.
        fail_torz.store(true, Ordering::SeqCst);
        let all_failed = api.handle_api_request("all", &search_req, "", None).await;
        assert_eq!(all_failed.status_code, 503);
        assert_eq!(all_failed.retry_after_secs, Some(60));
        assert!(!all_failed.body.contains("-secret"));
        assert_eq!(excluded_hits.load(Ordering::SeqCst), 0);

        // Successful aggregation + cache replay: verify quota & telemetry stat accounting.
        fail_torz.store(false, Ordering::SeqCst);
        fail_nzb.store(false, Ordering::SeqCst);
        let torz_hits_before = torz_hits.load(Ordering::SeqCst);
        let nzb_hits_before = nzb_hits.load(Ordering::SeqCst);
        let torz_quota_before = hub.remaining_hourly_quota("torz").await.unwrap();
        let nzb_quota_before = hub.remaining_hourly_quota("nzb").await.unwrap();
        let health_before = crate::telemetry::list_indexer_health_telemetry(&db).await?;
        let stat_before = |id: &str| {
            health_before
                .iter()
                .find(|r| r.indexer_id == id)
                .map(|r| (r.total_requests, r.total_errors))
                .unwrap_or((0, 0))
        };
        let (torz_req_before, torz_err_before) = stat_before("torz");
        let (nzb_req_before, nzb_err_before) = stat_before("nzb");

        let page0 = api
            .handle_api_request_with_walk("all", &search_req, "", None, Some("agg_walk"))
            .await;
        assert_eq!(page0.status_code, 200);
        assert_eq!(page0.retry_after_secs, None);
        assert_eq!(page0.body.matches("<item>").count(), 2);
        assert!(page0.body.contains("Torz.Newest"));
        assert!(page0.body.contains("Nzb.Middle"));
        assert!(!page0.body.contains("-secret"));
        assert_eq!(torz_hits.load(Ordering::SeqCst), torz_hits_before + 1);
        assert_eq!(nzb_hits.load(Ordering::SeqCst), nzb_hits_before + 1);
        assert_eq!(excluded_hits.load(Ordering::SeqCst), 0);
        assert_eq!(
            hub.remaining_hourly_quota("torz").await,
            Some(torz_quota_before - 1)
        );
        assert_eq!(
            hub.remaining_hourly_quota("nzb").await,
            Some(nzb_quota_before - 1)
        );
        let health_after_p0 = crate::telemetry::list_indexer_health_telemetry(&db).await?;
        let stat_after_p0 = |id: &str| {
            health_after_p0
                .iter()
                .find(|r| r.indexer_id == id)
                .map(|r| (r.total_requests, r.total_errors))
                .unwrap_or((0, 0))
        };
        assert_eq!(
            stat_after_p0("torz"),
            (torz_req_before + 1, torz_err_before)
        );
        assert_eq!(stat_after_p0("nzb"), (nzb_req_before + 1, nzb_err_before));

        // Cache replay on page 1: no upstream calls, no extra quota consumption, no extra stat increments.
        let page1_req = TorznabApiRequest {
            offset: Some(1),
            ..search_req
        };
        let page1 = api
            .handle_api_request_with_walk("all", &page1_req, "", None, Some("agg_walk"))
            .await;
        assert_eq!(page1.status_code, 200);
        assert_eq!(page1.retry_after_secs, None);
        assert_eq!(page1.body.matches("<item>").count(), 2);
        assert!(page1.body.contains("Nzb.Middle"));
        assert!(page1.body.contains("Torz.Oldest"));
        assert!(!page1.body.contains("-secret"));
        assert_eq!(torz_hits.load(Ordering::SeqCst), torz_hits_before + 1);
        assert_eq!(nzb_hits.load(Ordering::SeqCst), nzb_hits_before + 1);
        assert_eq!(excluded_hits.load(Ordering::SeqCst), 0);
        assert_eq!(
            hub.remaining_hourly_quota("torz").await,
            Some(torz_quota_before - 1)
        );
        assert_eq!(
            hub.remaining_hourly_quota("nzb").await,
            Some(nzb_quota_before - 1)
        );
        let health_after_p1 = crate::telemetry::list_indexer_health_telemetry(&db).await?;
        let stat_after_p1 = |id: &str| {
            health_after_p1
                .iter()
                .find(|r| r.indexer_id == id)
                .map(|r| (r.total_requests, r.total_errors))
                .unwrap_or((0, 0))
        };
        assert_eq!(
            stat_after_p1("torz"),
            (torz_req_before + 1, torz_err_before)
        );
        assert_eq!(stat_after_p1("nzb"), (nzb_req_before + 1, nzb_err_before));

        server.abort();
        Ok(())
    }

    #[test]
    fn render_search_rss_xml_emits_default_torznab_response() {
        let tokens = TorznabDownloadTokenCache::new();
        let goals = HashMap::new();
        let cand = ReleaseCandidate {
            id: "1".into(),
            indexer_id: "idx".into(),
            indexer_name: "Idx".into(),
            // One control character in a title would make the whole feed unreadable.
            title: "Sam\u{B}ple & Co".into(),
            download_url: "https://example.invalid/dl/1".into(),
            info_hash: None,
            size_bytes: 1024,
            seeders: Some(1),
            leechers: Some(0),
            is_freeleech: false,
            download_volume_factor: 1.0,
            upload_volume_factor: 1.0,
            published_at: Some(Utc::now()),
            categories: vec![5040],
            imdb_id: None,
            tmdb_id: None,
            tvdb_id: None,
            protocol: "torrent".into(),
            extra: Default::default(),
        };

        let xml = render_search_rss_xml(
            "Idx",
            &[cand],
            &tokens,
            "http://127.0.0.1:7878",
            None,
            &goals,
        )
        .unwrap();
        assert!(xml.contains("<title>Sample &amp; Co</title>"));
        assert!(xml.contains(r#"<torznab:response offset="0" total="1"/>"#));
        assert_eq!(xml.matches("<torznab:response ").count(), 1);

        let empty_xml =
            render_search_rss_xml("Idx", &[], &tokens, "http://127.0.0.1:7878", None, &goals)
                .unwrap();
        assert!(empty_xml.contains(r#"<torznab:response offset="0" total="0"/>"#));
    }

    #[tokio::test]
    async fn torznab_search_emits_paging_response_with_offset_total_and_unchanged_download(
    ) -> Result<()> {
        use axum::{routing::get, Router};
        use monarr_core::{
            config::{IndexerConfig, IndexerKind},
            EventBus,
        };
        use std::sync::atomic::{AtomicUsize, Ordering};

        let calls = Arc::new(AtomicUsize::new(0));
        let upstream_calls = calls.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        let items: String = (1..=5)
            .map(|i| {
                format!(
                    r#"<item><title>Release.{i}</title><guid>g{i}</guid><pubDate>Wed, 0{i} Jan 2024 00:00:00 +0000</pubDate><enclosure url="{base}/download/{i}?apikey=upstream-secret" length="70"/></item>"#
                )
            })
            .collect();
        let feed = format!(r#"<rss><channel>{items}</channel></rss>"#);
        let router = Router::new()
            .route(
                "/api",
                get(move || {
                    upstream_calls.fetch_add(1, Ordering::SeqCst);
                    let body = feed.clone();
                    async move { body }
                }),
            )
            .route("/download/{id}", get(|| async { "<nzb><file/></nzb>" }));
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let db = monarr_db::Database::open_in_memory()?;
        let cfg = IndexerConfig {
            id: "paged".into(),
            name: "Paged".into(),
            url: format!("{base}/api"),
            kind: IndexerKind::Newznab,
            categories: vec![5040],
            burst: 20,
            requests_per_minute: 120,
            ..Default::default()
        };
        let hub = IndexerHub::from_configs(&[cfg], db, EventBus::default())?;
        let api = hub.torznab_service();

        let make_req = |offset: usize, limit: usize| TorznabApiRequest {
            t: Some("search".into()),
            q: Some("Release".into()),
            offset: Some(offset),
            limit: Some(limit),
            ..Default::default()
        };

        let page0 = api
            .handle_api_request_with_walk("paged", &make_req(0, 2), "", None, Some("paging_walk"))
            .await;
        assert_eq!(page0.status_code, 200);
        assert!(page0
            .body
            .contains(r#"<torznab:response offset="0" total="5"/>"#));
        assert_eq!(page0.body.matches("<torznab:response ").count(), 1);
        assert_eq!(page0.body.matches("<item>").count(), 2);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let token0 = &page0.body.split_once("token=").unwrap().1[..32];
        let dl0 = api.handle_download_request("paged", token0).await?;
        assert_eq!(dl0.content_type.as_deref(), Some("application/x-nzb"));
        assert_eq!(dl0.filename.as_deref(), Some("release.nzb"));

        let page1 = api
            .handle_api_request_with_walk("paged", &make_req(2, 2), "", None, Some("paging_walk"))
            .await;
        assert_eq!(page1.status_code, 200);
        assert!(page1
            .body
            .contains(r#"<torznab:response offset="2" total="5"/>"#));
        assert_eq!(page1.body.matches("<item>").count(), 2);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let token1 = &page1.body.split_once("token=").unwrap().1[..32];
        let dl1 = api.handle_download_request("paged", token1).await?;
        assert_eq!(dl1.content_type.as_deref(), Some("application/x-nzb"));

        let out_of_range = api
            .handle_api_request_with_walk("paged", &make_req(10, 2), "", None, Some("paging_walk"))
            .await;
        assert_eq!(out_of_range.status_code, 200);
        assert!(out_of_range
            .body
            .contains(r#"<torznab:response offset="10" total="5"/>"#));
        assert_eq!(out_of_range.body.matches("<item>").count(), 0);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn torznab_jackett_combinators_support_all_comma_ids_tags_types_and_xml_errors(
    ) -> Result<()> {
        use axum::{extract::Path, routing::get, Router};
        use monarr_core::{
            config::{IndexerConfig, IndexerKind},
            EventBus, IndexerResource, IndexerResourceAction, SecretVault,
        };
        use serde_json::json;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        let app = Router::new().route(
            "/{id}",
            get(move |Path(id): Path<String>| {
                let base = base.clone();
                async move {
                    format!(
                        r#"<rss><channel><item><title>Release-{id}</title><guid>g-{id}</guid><enclosure url="{base}/dl/{id}?passkey=secret-key" length="128"/></item></channel></rss>"#
                    )
                }
            }),
        );
        let addr = listener.local_addr()?;
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let db = monarr_db::Database::open_in_memory()?;
        let hub = IndexerHub::from_configs(&[], db, EventBus::default())?;
        let vault = SecretVault::from_raw_key([9; 32]);

        let make_cfg = |id: &str, cat: u32, enabled: bool| IndexerConfig {
            id: id.into(),
            name: id.into(),
            url: format!("http://{addr}/{id}"),
            kind: IndexerKind::Newznab,
            categories: vec![cat],
            enabled,
            burst: 20,
            requests_per_minute: 120,
            ..Default::default()
        };
        for (id, cat, privacy, enabled) in [
            ("alpha", 5040, "public", true),
            ("beta", 2040, "private", true),
            ("gamma", 3010, "semi-public", true),
            ("disabled-ix", 7020, "public", false),
        ] {
            hub.upsert_runtime_indexer_with_meta(
                make_cfg(id, cat, enabled),
                "fixture",
                Some(privacy.into()),
                None,
            )
            .await;
        }
        hub.indexer_resource(
            &vault,
            IndexerResource::Tag,
            IndexerResourceAction::Create(json!({"label": "hd", "indexerIds": ["alpha", "beta"]})),
        )
        .await?;

        let api = hub.torznab_service();
        let req = |t: &str| TorznabApiRequest {
            t: Some(t.into()),
            ..Default::default()
        };

        // 1. `all` returns merged caps for enabled indexers only.
        let caps_all = api.handle_api_request("all", &req("caps"), "", None).await;
        assert_eq!(caps_all.status_code, 200);
        assert!(caps_all.body.contains("id=\"5040\""));
        assert!(caps_all.body.contains("id=\"2040\""));
        assert!(caps_all.body.contains("id=\"3010\""));
        assert!(!caps_all.body.contains("id=\"7020\""));

        // 2. Comma-separated indexer IDs (`alpha,gamma`) merge only those indexers.
        let caps_pair = api
            .handle_api_request("alpha,gamma", &req("caps"), "", None)
            .await;
        assert_eq!(caps_pair.status_code, 200);
        assert!(caps_pair.body.contains("id=\"5040\""));
        assert!(!caps_pair.body.contains("id=\"2040\""));
        assert!(caps_pair.body.contains("id=\"3010\""));

        let search_pair = api
            .handle_api_request("alpha,gamma", &req("search"), "", None)
            .await;
        assert_eq!(search_pair.status_code, 200);
        assert!(search_pair.body.contains("Release-alpha"));
        assert!(search_pair.body.contains("Release-gamma"));
        assert!(!search_pair.body.contains("Release-beta"));
        assert!(!search_pair.body.contains("secret-key"));

        // 3. Mixed ID + tag/type combinators (`gamma,tag:hd+type:private` -> gamma + beta).
        let caps_mixed = api
            .handle_api_request("gamma,tag:hd+type:private", &req("caps"), "", None)
            .await;
        assert_eq!(caps_mixed.status_code, 200);
        assert!(!caps_mixed.body.contains("id=\"5040\""));
        assert!(caps_mixed.body.contains("id=\"2040\""));
        assert!(caps_mixed.body.contains("id=\"3010\""));

        // 4. `all+!type:private` excludes private indexers.
        let caps_non_private = api
            .handle_api_request("all+!type:private", &req("caps"), "", None)
            .await;
        assert_eq!(caps_non_private.status_code, 200);
        assert!(caps_non_private.body.contains("id=\"5040\""));
        assert!(!caps_non_private.body.contains("id=\"2040\""));
        assert!(caps_non_private.body.contains("id=\"3010\""));

        // 5. Numeric Prowlarr stable IDs in comma-separated list work too.
        let alpha_num = prowlarr_stable_id("alpha");
        let caps_num = api
            .handle_api_request(&format!("{alpha_num},gamma"), &req("caps"), "", None)
            .await;
        assert_eq!(caps_num.status_code, 200);
        assert!(caps_num.body.contains("id=\"5040\""));
        assert!(caps_num.body.contains("id=\"3010\""));
        assert!(!caps_num.body.contains("id=\"2040\""));

        // 6. Fail-closed Torznab XML errors on unknown/negated/malformed combinators.
        for (selector, expected_status, expected_code) in [
            ("unknown-a,unknown-b", 404, "203"),
            ("!unknown-id", 400, "201"),
            ("alpha,", 400, "201"),
            ("alpha,,gamma", 400, "201"),
            ("alpha+!tag:nope", 400, "201"),
            ("alpha,bad$token", 400, "201"),
        ] {
            let resp = api
                .handle_api_request(selector, &req("caps"), "", None)
                .await;
            assert_eq!(resp.status_code, expected_status, "selector={selector}");
            assert!(
                resp.body.contains(&format!("code=\"{expected_code}\"")),
                "selector={selector} body={}",
                resp.body
            );
        }

        server.abort();
        Ok(())
    }

    #[test]
    fn idx14_torznab_download_url_encodes_indexer_id_and_apikey() {
        let tokens = TorznabDownloadTokenCache::new();
        let cands = vec![ReleaseCandidate {
            id: "1".into(),
            indexer_id: "idx&evil\"id".into(),
            indexer_name: "Evil".into(),
            title: "Test.Release.1080p".into(),
            download_url: "https://example.org/dl/1.torrent".into(),
            info_hash: None,
            size_bytes: 1234,
            seeders: Some(5),
            leechers: Some(1),
            is_freeleech: false,
            download_volume_factor: 1.0,
            upload_volume_factor: 1.0,
            published_at: None,
            categories: vec![5000],
            imdb_id: None,
            tmdb_id: None,
            tvdb_id: None,
            protocol: "torrent".into(),
            extra: BTreeMap::new(),
        }];
        let xml = render_scoped_rss(
            "test",
            &cands,
            0,
            1,
            &tokens,
            "http://127.0.0.1:9000",
            Some("k&x=\"y\""),
            &HashMap::new(),
            None,
        )
        .unwrap();
        assert!(
            xml.contains("idx%26evil%22id"),
            "xml missing encoded id: {xml}"
        );
        assert!(
            xml.contains("k%26x%3D%22y%22"),
            "xml missing encoded key: {xml}"
        );
    }
}
