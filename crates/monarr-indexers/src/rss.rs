use async_trait::async_trait;
use chrono::{DateTime, Utc};
use monarr_core::config::IndexerConfig;
use monarr_core::{
    redact_url_secrets, IndexerClient, MonarrError, ReleaseCandidate, Result, SearchQuery,
};
use quick_xml::events::{BytesStart, Event as XmlEvent};
use quick_xml::Reader;
use reqwest::Client;
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

const MAX_RSS_EXTRA_ENTRIES: usize = 64;
const MAX_RSS_EXTRA_KEY_LEN: usize = 64;
const MAX_RSS_EXTRA_VALUE_LEN: usize = 256;
const MAX_RSS_CONFLICT_VALUES: usize = 4;

const NYAA_DEFAULT_BASE_URL: &str = "https://nyaa.si";

impl super::IndexerHub {
    /// A delayed URL belongs to the credentials and route that produced it.
    /// Serializing IndexerConfig alone redacts every nonempty secret identically.
    pub async fn rss_source_scopes(
        &self,
        vault: &monarr_core::SecretVault,
    ) -> Result<std::collections::HashMap<String, serde_json::Value>> {
        let providers = self.indexers.read().await;
        let revision = self
            .resources
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .revision;
        self.db.ensure_indexer_revision(revision).await?;
        let mut scopes = std::collections::HashMap::new();
        for provider in providers.iter().filter(|p| p.cfg.enabled && p.searchable) {
            let cfg = &provider.cfg;
            let credentials = [&cfg.api_key, &cfg.api_user, &cfg.passkey, &cfg.cookie]
                .map(|value| value.as_ref().map(|value| value.expose_secret()));
            let input = serde_json::to_vec(&(
                "monarr.rss.source.v1",
                revision,
                cfg,
                credentials,
                &provider.direct_proxy,
                &provider.protocol,
                &provider.source_app,
                &provider.privacy,
                &provider.implementation,
                &provider.preset_id,
            ))
            .map_err(|_| MonarrError::Parse("invalid RSS source".into()))?;
            scopes.insert(
                cfg.id.clone(),
                serde_json::json!(*vault.derive_subkey(&input)),
            );
        }
        Ok(scopes)
    }
}

pub struct TorrentRssAdapter {
    cfg: IndexerConfig,
    http: Client,
}

impl TorrentRssAdapter {
    pub fn new(cfg: IndexerConfig, http: Client) -> Self {
        Self { cfg, http }
    }

    pub fn parse_rss_or_atom(
        indexer_id: &str,
        indexer_name: &str,
        xml: &str,
    ) -> Result<Vec<ReleaseCandidate>> {
        parse_feed_xml(indexer_id, indexer_name, xml, &[], None)
    }
}

#[async_trait]
impl IndexerClient for TorrentRssAdapter {
    fn id(&self) -> &str {
        &self.cfg.id
    }

    fn name(&self) -> &str {
        &self.cfg.name
    }

    fn kind_label(&self) -> &'static str {
        "torrent_rss"
    }

    async fn search(&self, query: &SearchQuery) -> Result<Vec<ReleaseCandidate>> {
        let url = self.cfg.url.trim();
        if url.is_empty() {
            return Err(MonarrError::Config(format!(
                "TorrentRss indexer '{}' requires a non-empty url",
                self.cfg.id
            )));
        }
        let validated = crate::validate_indexer_url_for_kind(url, &self.cfg.id, self.cfg.kind)?;
        let resp = crate::gate::send_req_gated(
            self.http.get(validated.as_str()),
            self.cfg.proxy_url.as_deref(),
        )
        .await
        .map_err(|e| match e {
            crate::gate::GateSendError::Rejected(_) => e.into_monarr_error(&self.cfg.id),
            crate::gate::GateSendError::Transport(msg) => MonarrError::Indexer {
                indexer: self.cfg.id.clone(),
                message: format!("request failed ({}): {msg}", redact_url_secrets(url)),
            },
        })?;
        if !resp.status().is_success() {
            if resp.status() == reqwest::StatusCode::TOO_MANY_REQUESTS {
                return Err(crate::http_status_error(
                    &self.cfg.id,
                    resp.status(),
                    resp.headers(),
                    "",
                ));
            }
            return Err(MonarrError::Indexer {
                indexer: self.cfg.id.clone(),
                message: format!("HTTP {} from {}", resp.status(), redact_url_secrets(url)),
            });
        }
        let base = feed_base(&validated, resp.url());
        let body = crate::read_bounded_text(resp, crate::MAX_INDEXER_RESPONSE_BYTES)
            .await
            .map_err(|e| MonarrError::Indexer {
                indexer: self.cfg.id.clone(),
                message: e.to_string(),
            })?;

        let mut items = parse_feed_xml(&self.cfg.id, &self.cfg.name, &body, &[], base.as_ref())?;
        if let Some(filter_text) = query
            .text
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let tokens: Vec<String> = filter_text
                .split_whitespace()
                .map(|w| w.to_ascii_lowercase())
                .collect();
            items.retain(|cand| {
                let title_l = cand.title.to_ascii_lowercase();
                tokens.iter().all(|tok| title_l.contains(tok))
            });
        }
        Ok(items)
    }

    async fn test_connection(&self) -> Result<String> {
        let items = self.search(&SearchQuery::default()).await?;
        Ok(format!("torrent_rss ok ({} items)", items.len()))
    }
}

pub struct NyaaAdapter {
    cfg: IndexerConfig,
    http: Client,
}

impl NyaaAdapter {
    pub fn new(cfg: IndexerConfig, http: Client) -> Self {
        Self { cfg, http }
    }

    fn base_url(&self) -> &str {
        let trimmed = self.cfg.url.trim().trim_end_matches('/');
        if trimmed.is_empty() {
            NYAA_DEFAULT_BASE_URL
        } else {
            trimmed
        }
    }

    fn build_search_url(&self, query: &SearchQuery) -> Result<String> {
        let base = self.base_url();
        let mut parsed =
            url::Url::parse(&format!("{base}/")).map_err(|e| MonarrError::Indexer {
                indexer: self.cfg.id.clone(),
                message: format!("invalid Nyaa url: {e}"),
            })?;
        {
            let mut qp = parsed.query_pairs_mut();
            qp.append_pair("page", "rss");
            if let Some(text) = query
                .text
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                qp.append_pair("q", text);
            }
            if let Some(c) = self
                .cfg
                .extra_params
                .get("c")
                .or_else(|| self.cfg.extra_params.get("category"))
                .map(String::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                qp.append_pair("c", c);
            } else if !query.categories.is_empty() || !self.cfg.categories.is_empty() {
                let cats = if !query.categories.is_empty() {
                    &query.categories
                } else {
                    &self.cfg.categories
                };
                if cats.contains(&5070) {
                    qp.append_pair("c", "1_2");
                } else {
                    qp.append_pair("c", "0_0");
                }
            } else {
                qp.append_pair("c", "0_0");
            }
        }
        Ok(parsed.to_string())
    }

    pub fn parse_nyaa_xml(
        indexer_id: &str,
        indexer_name: &str,
        default_categories: &[u32],
        xml: &str,
    ) -> Result<Vec<ReleaseCandidate>> {
        parse_feed_xml(indexer_id, indexer_name, xml, default_categories, None)
    }
}

#[async_trait]
impl IndexerClient for NyaaAdapter {
    fn id(&self) -> &str {
        &self.cfg.id
    }

    fn name(&self) -> &str {
        &self.cfg.name
    }

    fn kind_label(&self) -> &'static str {
        "nyaa"
    }

    async fn search(&self, query: &SearchQuery) -> Result<Vec<ReleaseCandidate>> {
        let url = self.build_search_url(query)?;
        let validated = crate::validate_indexer_url_for_kind(&url, &self.cfg.id, self.cfg.kind)?;
        let resp = crate::gate::send_req_gated(self.http.get(&url), self.cfg.proxy_url.as_deref())
            .await
            .map_err(|e| match e {
                crate::gate::GateSendError::Rejected(_) => e.into_monarr_error(&self.cfg.id),
                crate::gate::GateSendError::Transport(msg) => MonarrError::Indexer {
                    indexer: self.cfg.id.clone(),
                    message: format!("request failed ({}): {msg}", redact_url_secrets(&url)),
                },
            })?;
        if !resp.status().is_success() {
            if resp.status() == reqwest::StatusCode::TOO_MANY_REQUESTS {
                return Err(crate::http_status_error(
                    &self.cfg.id,
                    resp.status(),
                    resp.headers(),
                    "",
                ));
            }
            return Err(MonarrError::Indexer {
                indexer: self.cfg.id.clone(),
                message: format!("HTTP {} from {}", resp.status(), redact_url_secrets(&url)),
            });
        }
        let base = feed_base(&validated, resp.url());
        let body = crate::read_bounded_text(resp, crate::MAX_INDEXER_RESPONSE_BYTES)
            .await
            .map_err(|e| MonarrError::Indexer {
                indexer: self.cfg.id.clone(),
                message: e.to_string(),
            })?;
        let default_cats = if self.cfg.categories.is_empty() {
            vec![5070]
        } else {
            self.cfg.categories.clone()
        };
        parse_feed_xml(
            &self.cfg.id,
            &self.cfg.name,
            &body,
            &default_cats,
            base.as_ref(),
        )
    }

    async fn test_connection(&self) -> Result<String> {
        let items = self
            .search(&SearchQuery {
                limit: Some(5),
                ..Default::default()
            })
            .await?;
        Ok(format!("nyaa ok ({} items)", items.len()))
    }
}

#[derive(Default)]
struct FeedItemState {
    in_item: bool,
    current_tag: String,
    current_prefix: String,
    title: String,
    guid: String,
    enclosure_url: String,
    enclosure_priority: u8,
    enclosure_length: Option<u64>,
    atom_link_url: String,
    link_text: String,
    size_bytes: u64,
    pub_date: Option<DateTime<Utc>>,
    seeders: Option<u32>,
    leechers: Option<u32>,
    peers: Option<u32>,
    info_hash: Option<String>,
    imdb_id: Option<String>,
    tmdb_id: Option<u64>,
    tvdb_id: Option<u64>,
    dl_factor: f64,
    ul_factor: f64,
    categories: Vec<u32>,
    extra: BTreeMap<String, String>,
    conflicted_extra: BTreeSet<&'static str>,
    text_buf: String,
}

impl FeedItemState {
    fn reset(&mut self) {
        self.title.clear();
        self.guid.clear();
        self.enclosure_url.clear();
        self.enclosure_priority = 0;
        self.enclosure_length = None;
        self.atom_link_url.clear();
        self.link_text.clear();
        self.size_bytes = 0;
        self.pub_date = None;
        self.seeders = None;
        self.leechers = None;
        self.peers = None;
        self.info_hash = None;
        self.imdb_id = None;
        self.tmdb_id = None;
        self.tvdb_id = None;
        self.dl_factor = 1.0;
        self.ul_factor = 1.0;
        self.categories.clear();
        self.extra.clear();
        self.conflicted_extra.clear();
        self.text_buf.clear();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MetadataExtraKind {
    RecordingId,
    ForeignTrackId,
    ForeignReleaseId,
    Isbn,
    Asin,
    Language,
    Medium,
}

impl MetadataExtraKind {
    const fn canonical_key(self) -> &'static str {
        match self {
            Self::RecordingId => "recording_id",
            Self::ForeignTrackId => "foreign_track_id",
            Self::ForeignReleaseId => "foreign_release_id",
            Self::Isbn => "isbn",
            Self::Asin => "asin",
            Self::Language => "language",
            Self::Medium => "medium",
        }
    }

    fn from_attr_name(name: &str) -> Option<Self> {
        match name {
            "recording_id"
            | "recordingid"
            | "musicbrainz_recording_id"
            | "musicbrainzrecordingid"
            | "mb_recording_id"
            | "mbrecordingid" => Some(Self::RecordingId),
            "foreign_track_id"
            | "foreigntrackid"
            | "musicbrainz_track_id"
            | "musicbrainztrackid"
            | "mb_track_id"
            | "mbtrackid" => Some(Self::ForeignTrackId),
            "foreign_release_id"
            | "foreignreleaseid"
            | "musicbrainz_release_id"
            | "musicbrainzreleaseid"
            | "mb_release_id"
            | "mbreleaseid" => Some(Self::ForeignReleaseId),
            "isbn" | "isbn10" | "isbn-10" | "isbn_10" | "isbn13" | "isbn-13" | "isbn_13"
            | "edition_isbn" | "editionisbn" => Some(Self::Isbn),
            "asin" | "edition_asin" | "editionasin" => Some(Self::Asin),
            "language" | "lang" => Some(Self::Language),
            "medium" | "media" => Some(Self::Medium),
            _ => None,
        }
    }
}

fn normalize_mb_uuid(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 64 {
        return None;
    }
    let parsed = Uuid::parse_str(trimmed).ok()?;
    if parsed.is_nil() {
        return None;
    }
    Some(parsed.to_string())
}

fn normalize_isbn(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 32 {
        return None;
    }
    let clean: String = trimmed
        .chars()
        .filter(|c| *c != '-' && !c.is_ascii_whitespace())
        .map(|c| c.to_ascii_uppercase())
        .collect();
    let bytes = clean.as_bytes();
    if bytes.len() == 10 {
        if !bytes[..9].iter().all(u8::is_ascii_digit) {
            return None;
        }
        let last = bytes[9];
        if !(last.is_ascii_digit() || last == b'X') {
            return None;
        }
        let sum: u32 = bytes
            .iter()
            .enumerate()
            .map(|(i, &b)| {
                let d = if b == b'X' { 10 } else { u32::from(b - b'0') };
                (10 - i as u32) * d
            })
            .sum();
        if !sum.is_multiple_of(11) {
            return None;
        }
        return Some(clean);
    }
    if bytes.len() == 13 && (clean.starts_with("978") || clean.starts_with("979")) {
        if !bytes.iter().all(u8::is_ascii_digit) {
            return None;
        }
        let sum: u32 = bytes
            .iter()
            .enumerate()
            .map(|(i, &b)| {
                let d = u32::from(b - b'0');
                if i % 2 == 0 {
                    d
                } else {
                    d * 3
                }
            })
            .sum();
        if !sum.is_multiple_of(10) {
            return None;
        }
        return Some(clean);
    }
    None
}

fn normalize_asin(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.len() != 10 {
        return None;
    }
    let norm = trimmed.to_ascii_uppercase();
    if !norm.bytes().all(|b| b.is_ascii_alphanumeric()) || norm.bytes().all(|b| b == b'0') {
        return None;
    }
    Some(norm)
}

fn normalize_bounded_tag_value(raw: &str, max_len: usize) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > max_len
        || trimmed.chars().any(char::is_control)
        || !trimmed.chars().any(|c| c.is_alphanumeric())
    {
        return None;
    }
    let collapsed: String = trimmed.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.len() > max_len {
        return None;
    }
    Some(collapsed.to_ascii_lowercase())
}

fn normalize_metadata_extra_value(kind: MetadataExtraKind, raw: &str) -> Option<String> {
    match kind {
        MetadataExtraKind::RecordingId
        | MetadataExtraKind::ForeignTrackId
        | MetadataExtraKind::ForeignReleaseId => normalize_mb_uuid(raw),
        MetadataExtraKind::Isbn => normalize_isbn(raw),
        MetadataExtraKind::Asin => normalize_asin(raw),
        MetadataExtraKind::Language | MetadataExtraKind::Medium => {
            normalize_bounded_tag_value(raw, MAX_RSS_EXTRA_VALUE_LEN.min(64))
        }
    }
}

fn append_extra_conflict(extra: &mut BTreeMap<String, String>, key: &str, val: &str) {
    let conflict_key = format!("conflict_{key}");
    if let Some(existing) = extra.get_mut(&conflict_key) {
        if existing.split(',').any(|item| item == val)
            || existing.split(',').count() >= MAX_RSS_CONFLICT_VALUES
        {
            return;
        }
        if existing.len() + 1 + val.len() <= MAX_RSS_EXTRA_VALUE_LEN {
            existing.push(',');
            existing.push_str(val);
        }
    } else if extra.len() < MAX_RSS_EXTRA_ENTRIES && val.len() <= MAX_RSS_EXTRA_VALUE_LEN {
        extra.insert(conflict_key, val.to_string());
    }
}

fn record_canonical_metadata_extra(
    extra: &mut BTreeMap<String, String>,
    conflicted: &mut BTreeSet<&'static str>,
    kind: MetadataExtraKind,
    raw_val: &str,
) {
    let key = kind.canonical_key();
    let Some(norm) = normalize_metadata_extra_value(kind, raw_val) else {
        let prev = extra.remove(key);
        conflicted.insert(key);
        if let Some(prev) = prev {
            append_extra_conflict(extra, key, &prev);
        }
        append_extra_conflict(extra, key, "1");
        return;
    };
    if conflicted.contains(key) {
        append_extra_conflict(extra, key, &norm);
        return;
    }
    match extra.get(key) {
        Some(existing) if existing == &norm => {}
        Some(existing) => {
            let prev = existing.clone();
            extra.remove(key);
            conflicted.insert(key);
            append_extra_conflict(extra, key, &prev);
            append_extra_conflict(extra, key, &norm);
        }
        None => {
            if extra.len() < MAX_RSS_EXTRA_ENTRIES {
                extra.insert(key.to_string(), norm);
            }
        }
    }
}

/// Normalize and record recognized unambiguous metadata attributes (`recording_id`,
/// `foreign_track_id`, `foreign_release_id`, `isbn`, `asin`, `language`, `medium`).
/// Returns `false` for unrecognized or opaque attributes (such as `release_id` / `track_id`).
pub(crate) fn record_canonical_metadata_attr(
    extra: &mut BTreeMap<String, String>,
    conflicted: &mut BTreeSet<&'static str>,
    attr_name: &str,
    raw_val: &str,
) -> bool {
    let normalized_name = attr_name.trim().to_ascii_lowercase();
    let Some(kind) = MetadataExtraKind::from_attr_name(&normalized_name) else {
        return false;
    };
    record_canonical_metadata_extra(extra, conflicted, kind, raw_val);
    true
}

fn split_tag_name(raw: &[u8]) -> (String, String) {
    let full = String::from_utf8_lossy(raw);
    match full.rsplit_once(':') {
        Some((ns, local)) => (ns.to_ascii_lowercase(), local.to_ascii_lowercase()),
        None => (String::new(), full.to_ascii_lowercase()),
    }
}

pub(crate) fn attr_value(attr: &quick_xml::events::attributes::Attribute<'_>) -> String {
    attr.normalized_value(quick_xml::XmlVersion::Implicit1_0)
        .map(|s| s.into_owned())
        .unwrap_or_else(|_| String::from_utf8_lossy(attr.value.as_ref()).to_string())
}

fn handle_feed_element_attrs(e: &BytesStart<'_>, local: &str, state: &mut FeedItemState) {
    if matches!(local, "enclosure" | "link") {
        let mut href = String::new();
        let mut rel = String::new();
        let mut mime = String::new();
        let mut length: Option<u64> = None;
        for attr in e.attributes().flatten() {
            let k = String::from_utf8_lossy(attr.key.as_ref()).to_ascii_lowercase();
            let v = attr_value(&attr);
            match k.as_str() {
                "url" if local == "enclosure" => href = v,
                "href" if local == "link" => href = v,
                "rel" => rel = v.trim().to_ascii_lowercase(),
                "type" => {
                    mime = v
                        .split(';')
                        .next()
                        .unwrap_or("")
                        .trim()
                        .to_ascii_lowercase()
                }
                "length" => length = v.parse::<u64>().ok().filter(|v| *v > 0),
                _ => {}
            }
        }
        let link = href.trim();
        if link.is_empty() {
            return;
        }
        let torrent = matches!(
            mime.as_str(),
            "application/x-bittorrent" | "application/bittorrent"
        );
        if local == "enclosure"
            || rel == "enclosure"
            || (torrent && matches!(rel.as_str(), "" | "alternate"))
        {
            // Some feeds enclose both the release and cover art. Keep the
            // chosen URL and its length together regardless of element order.
            let priority = if torrent {
                3
            } else if link
                .split(['?', '#'])
                .next()
                .is_some_and(|p| p.to_ascii_lowercase().ends_with(".torrent"))
                || crate::download::is_magnet_uri(link)
            {
                2
            } else if mime.starts_with("image/")
                || mime.starts_with("audio/")
                || mime.starts_with("video/")
            {
                return;
            } else {
                1
            };
            if priority > state.enclosure_priority {
                state.enclosure_priority = priority;
                state.enclosure_url = href;
                state.enclosure_length = length;
            }
        } else if state.atom_link_url.is_empty() {
            state.atom_link_url = href;
        }
    } else if local == "attr" {
        let mut k_name = String::new();
        let mut k_val = String::new();
        for attr in e.attributes().flatten() {
            let k = String::from_utf8_lossy(attr.key.as_ref()).to_ascii_lowercase();
            let v = attr_value(&attr);
            if k == "name" {
                k_name = v.trim().to_ascii_lowercase();
            } else if k == "value" {
                k_val = v;
            }
        }
        if record_canonical_metadata_attr(
            &mut state.extra,
            &mut state.conflicted_extra,
            &k_name,
            &k_val,
        ) {
            return;
        }
        match k_name.as_str() {
            "seeders" => state.seeders = k_val.trim().parse().ok(),
            "leechers" => state.leechers = k_val.trim().parse().ok(),
            "peers" => state.peers = k_val.trim().parse().ok(),
            "size" => {
                if let Ok(sz) = k_val.trim().parse::<u64>() {
                    state.size_bytes = sz;
                }
            }
            "infohash" => {
                let clean = k_val.trim().to_ascii_lowercase();
                if !clean.is_empty() {
                    state.info_hash = Some(clean);
                }
            }
            "imdb" | "imdbid" => {
                let trimmed = k_val.trim();
                let digits = trimmed.trim_start_matches("tt");
                if !digits.is_empty() && digits.chars().any(|c| c != '0') {
                    let clean = if trimmed.starts_with("tt") {
                        trimmed.to_string()
                    } else {
                        format!("tt{digits}")
                    };
                    state.imdb_id = Some(clean);
                }
            }
            "tmdbid" | "tmdb" => state.tmdb_id = k_val.trim().parse().ok(),
            "tvdbid" | "tvdb" => state.tvdb_id = k_val.trim().parse().ok(),
            "downloadvolumefactor" => {
                if let Ok(f) = k_val.trim().parse::<f64>() {
                    state.dl_factor = f;
                }
            }
            "uploadvolumefactor" => {
                if let Ok(f) = k_val.trim().parse::<f64>() {
                    state.ul_factor = f;
                }
            }
            "category" => {
                if let Ok(cat) = k_val.trim().parse::<u32>() {
                    state.categories.push(cat);
                }
            }
            "" => {}
            other => {
                let key = other.trim();
                let val = k_val.trim();
                if !key.is_empty()
                    && key.len() <= MAX_RSS_EXTRA_KEY_LEN
                    && !val.is_empty()
                    && val.len() <= MAX_RSS_EXTRA_VALUE_LEN
                    && !val.chars().any(char::is_control)
                {
                    if key == "tag" {
                        if let Some(existing) = state.extra.get_mut("tag") {
                            if !existing.split(',').any(|t| t == val)
                                && existing.len() + 1 + val.len() <= MAX_RSS_EXTRA_VALUE_LEN
                            {
                                existing.push(',');
                                existing.push_str(val);
                            }
                        } else if state.extra.len() < MAX_RSS_EXTRA_ENTRIES {
                            state.extra.insert("tag".to_string(), val.to_string());
                        }
                    } else if !state.extra.contains_key(key)
                        && state.extra.len() < MAX_RSS_EXTRA_ENTRIES
                    {
                        state.extra.insert(key.to_string(), val.to_string());
                    }
                }
            }
        }
    }
}

fn commit_tag_text(state: &mut FeedItemState) {
    let text = state.text_buf.trim().to_string();
    state.text_buf.clear();
    if text.is_empty() {
        return;
    }
    match state.current_tag.as_str() {
        "title" => state.title.push_str(&text),
        "guid" | "id" if state.current_prefix.is_empty() => {
            if state.guid.is_empty() {
                state.guid.push_str(&text);
            }
        }
        "link" => {
            if state.link_text.is_empty() {
                state.link_text.push_str(&text);
            }
        }
        "contentlength" => {
            if let Ok(sz) = text.parse::<u64>() {
                if sz > 0 {
                    state.size_bytes = sz;
                }
            }
        }
        "size" => {
            if state.current_prefix == "nyaa" {
                if let Some(sz) = parse_human_size(&text) {
                    state.size_bytes = sz;
                }
            } else if let Ok(sz) = text.parse::<u64>() {
                state.size_bytes = sz;
            }
        }
        "infohash" => {
            let clean = text.to_ascii_lowercase();
            if !clean.is_empty() {
                state.info_hash = Some(clean);
            }
        }
        "seeders" => state.seeders = text.parse().ok(),
        "leechers" => state.leechers = text.parse().ok(),
        "pubdate" | "published" | "updated" => {
            if let Ok(dt) = DateTime::parse_from_rfc2822(&text) {
                state.pub_date = Some(dt.with_timezone(&Utc));
            } else if let Ok(dt) = DateTime::parse_from_rfc3339(&text) {
                state.pub_date = Some(dt.with_timezone(&Utc));
            }
        }
        "trusted" | "remake" | "category" | "categoryid" if state.current_prefix == "nyaa" => {
            state
                .extra
                .insert(format!("nyaa_{}", state.current_tag), text);
        }
        _ => {}
    }
}

// Bind relative links only to the same origin that supplied this feed.
// Never copy feed query credentials, userinfo, fragments or an xml:base.
// Explicit absolute links still pass through the normal download policy.
fn feed_base(configured: &url::Url, response: &url::Url) -> Option<url::Url> {
    if !matches!(response.scheme(), "http" | "https")
        || response.origin() != configured.origin()
        || !response.username().is_empty()
        || response.password().is_some()
    {
        return None;
    }
    let mut base = response.clone();
    base.set_query(None);
    base.set_fragment(None);
    Some(base)
}

fn feed_link(value: &str, base: Option<&url::Url>) -> Option<String> {
    let value = value.trim();
    if value.is_empty()
        || value.starts_with("//")
        || value.starts_with('#')
        || value.contains('\\')
        || value.chars().any(char::is_control)
    {
        return None;
    }
    if let Ok(url) = url::Url::parse(value) {
        return (url.username().is_empty() && url.password().is_none()).then(|| value.to_owned());
    }
    let base = base?;
    let joined = base.join(value).ok()?;
    (joined.origin() == base.origin()
        && joined.username().is_empty()
        && joined.password().is_none())
    .then(|| joined.to_string())
}

fn parse_feed_xml(
    indexer_id: &str,
    indexer_name: &str,
    xml: &str,
    default_categories: &[u32],
    base: Option<&url::Url>,
) -> Result<Vec<ReleaseCandidate>> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(false);

    let mut results = Vec::new();
    let mut state = FeedItemState {
        dl_factor: 1.0,
        ul_factor: 1.0,
        ..Default::default()
    };

    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(XmlEvent::Start(ref e)) => {
                let (ns, local) = split_tag_name(e.name().as_ref());
                if local == "item" || local == "entry" {
                    state.in_item = true;
                    state.reset();
                } else if state.in_item {
                    state.current_prefix = ns;
                    state.current_tag = local.clone();
                    state.text_buf.clear();
                    handle_feed_element_attrs(e, &local, &mut state);
                }
            }
            Ok(XmlEvent::Empty(ref e)) if state.in_item => {
                let (_, local) = split_tag_name(e.name().as_ref());
                handle_feed_element_attrs(e, &local, &mut state);
            }
            Ok(XmlEvent::Text(ref e)) if state.in_item => {
                let txt = e
                    .decode()
                    .map(|s| s.into_owned())
                    .unwrap_or_else(|_| String::from_utf8_lossy(e.as_ref()).to_string());
                state.text_buf.push_str(&txt);
            }
            Ok(XmlEvent::GeneralRef(ref e)) if state.in_item => {
                let resolved = if let Ok(Some(ch)) = e.resolve_char_ref() {
                    ch.to_string()
                } else {
                    let raw = e.decode().unwrap_or_default();
                    quick_xml::escape::resolve_xml_entity(&raw)
                        .unwrap_or_default()
                        .to_string()
                };
                if !resolved.is_empty() {
                    state.text_buf.push_str(&resolved);
                }
            }
            Ok(XmlEvent::CData(ref e)) if state.in_item => {
                let txt = String::from_utf8_lossy(e.as_ref()).to_string();
                state.text_buf.push_str(&txt);
            }
            Ok(XmlEvent::End(ref e)) => {
                let (_, local) = split_tag_name(e.name().as_ref());
                if (local == "item" || local == "entry") && state.in_item {
                    state.in_item = false;
                    let link = if !state.enclosure_url.is_empty() {
                        &state.enclosure_url
                    } else if !state.link_text.trim().is_empty() {
                        &state.link_text
                    } else {
                        &state.atom_link_url
                    };
                    // A plain relative page link is not evidence of a download.
                    let direct = state.enclosure_priority > 0
                        || link
                            .split(['?', '#'])
                            .next()
                            .is_some_and(|p| p.trim().to_ascii_lowercase().ends_with(".torrent"));
                    if let Some(final_link) = feed_link(link, base.filter(|_| direct))
                        .filter(|_| !state.title.trim().is_empty())
                    {
                        let leechers =
                            state
                                .leechers
                                .or_else(|| match (state.peers, state.seeders) {
                                    (Some(p), Some(s)) => Some(p.saturating_sub(s)),
                                    _ => None,
                                });
                        let categories = if state.categories.is_empty() {
                            default_categories.to_vec()
                        } else {
                            state.categories.clone()
                        };
                        // Preserve feed item identity across polls without leaking passkey-bearing
                        // GUIDs or enclosure URLs into ReleaseCandidate::id.
                        let source = if state.guid.trim().is_empty() {
                            final_link.as_str()
                        } else {
                            state.guid.trim()
                        };
                        let digest =
                            sha256_bytes(format!("{indexer_id}\0torrent\0{source}").as_bytes());
                        let mut id = [0_u8; 16];
                        id.copy_from_slice(&digest[..16]);
                        results.push(ReleaseCandidate {
                            id: Uuid::from_bytes(id).to_string(),
                            indexer_id: indexer_id.to_string(),
                            indexer_name: indexer_name.to_string(),
                            title: state.title.trim().to_string(),
                            download_url: final_link,
                            info_hash: state.info_hash.clone(),
                            size_bytes: if state.size_bytes > 0 {
                                state.size_bytes
                            } else {
                                state.enclosure_length.unwrap_or_default()
                            },
                            seeders: state.seeders,
                            leechers,
                            is_freeleech: state.dl_factor == 0.0,
                            download_volume_factor: state.dl_factor,
                            upload_volume_factor: state.ul_factor,
                            published_at: state.pub_date,
                            categories,
                            imdb_id: state.imdb_id.clone(),
                            tmdb_id: state.tmdb_id,
                            tvdb_id: state.tvdb_id,
                            protocol: "torrent".to_string(),
                            extra: state.extra.clone(),
                        });
                    }
                } else if state.in_item {
                    commit_tag_text(&mut state);
                }
                state.current_tag.clear();
                state.current_prefix.clear();
            }
            Ok(XmlEvent::Eof) => break,
            Err(e) => {
                return Err(MonarrError::Parse(format!(
                    "feed xml parse failed for {indexer_id}: {e}"
                )));
            }
            _ => {}
        }
        buf.clear();
    }

    Ok(results)
}

pub fn parse_human_size(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(n) = trimmed.parse::<u64>() {
        return Some(n);
    }
    let mut num_end = 0;
    for (idx, ch) in trimmed.char_indices() {
        if ch.is_ascii_digit() || ch == '.' {
            num_end = idx + ch.len_utf8();
        } else {
            break;
        }
    }
    if num_end == 0 {
        return None;
    }
    let val: f64 = trimmed[..num_end].parse().ok()?;
    let unit = trimmed[num_end..].trim().to_ascii_lowercase();
    let mult: f64 = match unit.as_str() {
        "" | "b" | "byte" | "bytes" => 1.0,
        "kib" => 1024.0,
        "kb" => 1000.0,
        "mib" => 1024.0 * 1024.0,
        "mb" => 1_000_000.0,
        "gib" => 1024.0 * 1024.0 * 1024.0,
        "gb" => 1_000_000_000.0,
        "tib" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
        "tb" => 1_000_000_000_000.0,
        _ => return None,
    };
    if val < 0.0 || !val.is_finite() {
        return None;
    }
    Some((val * mult).round() as u64)
}

// ---- Bounded Shared RSS Ring Cache & 32-byte Authkey Rotation Detector ----

pub const MAX_RSS_RING_INDEXERS: usize = 64;
pub const MAX_RSS_ITEMS_PER_INDEXER: usize = 100;
pub const RSS_RING_TTL_HOURS: i64 = 2;

#[derive(Debug, Clone)]
pub struct CachedRssEntry {
    pub dedup_key: String,
    pub candidate: ReleaseCandidate,
    pub cached_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
struct IndexerRssRing {
    client: Option<std::sync::Weak<dyn monarr_core::IndexerClient>>,
    generic: bool,
    items: std::collections::VecDeque<CachedRssEntry>,
    dedup_keys: std::collections::HashSet<String>,
    last_polled_at: DateTime<Utc>,
    authkey_fingerprint: Option<[u8; 32]>,
}

#[derive(Debug, Clone)]
struct RssRingStore {
    order: std::collections::VecDeque<String>,
    map: std::collections::HashMap<String, IndexerRssRing>,
}

/// Bounded shared RSS cache (`64` indexers × `100` items, 2h TTL) preventing
/// double-polling across Sonarr RSS, Radarr RSS, CrossSeed, and Torznab proxy.
#[derive(Clone)]
pub struct RssRingCache {
    inner: std::sync::Arc<std::sync::Mutex<RssRingStore>>,
}

impl Default for RssRingCache {
    fn default() -> Self {
        Self::new()
    }
}

impl RssRingCache {
    pub fn new() -> Self {
        Self {
            inner: std::sync::Arc::new(std::sync::Mutex::new(RssRingStore {
                order: std::collections::VecDeque::with_capacity(MAX_RSS_RING_INDEXERS),
                map: std::collections::HashMap::with_capacity(MAX_RSS_RING_INDEXERS),
            })),
        }
    }

    fn touch_lru(order: &mut std::collections::VecDeque<String>, id: &str) {
        order.retain(|k| k != id);
        order.push_back(id.to_string());
    }

    /// Record a freshly polled RSS batch for `indexer_id`.
    /// Returns `(new_items_count, authkey_rotated)`.
    pub fn record_poll(&self, indexer_id: &str, items: &[ReleaseCandidate]) -> (usize, bool) {
        self.record_scoped_poll(indexer_id, items, None, false)
    }

    pub(super) fn record_scoped_poll(
        &self,
        indexer_id: &str,
        items: &[ReleaseCandidate],
        client: Option<std::sync::Weak<dyn monarr_core::IndexerClient>>,
        generic: bool,
    ) -> (usize, bool) {
        let now = Utc::now();
        let cutoff = now - chrono::Duration::hours(RSS_RING_TTL_HOURS);
        let new_fp = items
            .iter()
            .find_map(|c| extract_authkey_fingerprint(&c.download_url));

        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let is_unscoped = client.is_none();
        let mut ring = guard
            .map
            .remove(indexer_id)
            .filter(|ring| match (&ring.client, &client) {
                (_, None) => true,
                (Some(a), Some(b)) => a.ptr_eq(b),
                (None, Some(_)) => false,
            })
            .unwrap_or_else(|| IndexerRssRing {
                client,
                generic,
                items: std::collections::VecDeque::with_capacity(MAX_RSS_ITEMS_PER_INDEXER),
                dedup_keys: std::collections::HashSet::with_capacity(MAX_RSS_ITEMS_PER_INDEXER),
                last_polled_at: now,
                authkey_fingerprint: None,
            });
        if is_unscoped {
            ring.client = None;
        }

        while let Some(front) = ring.items.front() {
            if front.cached_at < cutoff {
                if let Some(evicted) = ring.items.pop_front() {
                    ring.dedup_keys.remove(&evicted.dedup_key);
                }
            } else {
                break;
            }
        }

        let authkey_rotated = match (ring.authkey_fingerprint, new_fp) {
            (Some(old_fp), Some(cur_fp)) => old_fp != cur_fp,
            _ => false,
        };
        if authkey_rotated {
            ring.items.clear();
            ring.dedup_keys.clear();
        }
        ring.generic = generic;
        if let Some(cur_fp) = new_fp {
            ring.authkey_fingerprint = Some(cur_fp);
        }

        let mut new_count = 0usize;
        for cand in items {
            let dedup_key = cand
                .info_hash
                .as_deref()
                .map(|h| format!("{}:{}", cand.indexer_id, h.to_ascii_lowercase()))
                .unwrap_or_else(|| format!("{}:{}", cand.indexer_id, cand.id));
            if ring.dedup_keys.contains(&dedup_key) {
                continue;
            }
            if ring.items.len() >= MAX_RSS_ITEMS_PER_INDEXER {
                if let Some(evicted) = ring.items.pop_front() {
                    ring.dedup_keys.remove(&evicted.dedup_key);
                }
            }
            ring.dedup_keys.insert(dedup_key.clone());
            ring.items.push_back(CachedRssEntry {
                dedup_key,
                candidate: cand.clone(),
                cached_at: now,
            });
            new_count += 1;
        }
        ring.last_polled_at = now;

        while guard.map.len() >= MAX_RSS_RING_INDEXERS {
            if let Some(oldest) = guard.order.pop_front() {
                guard.map.remove(&oldest);
            } else {
                break;
            }
        }
        Self::touch_lru(&mut guard.order, indexer_id);
        guard.map.insert(indexer_id.to_string(), ring);
        (new_count, authkey_rotated)
    }

    /// A previous adapter or a category-specific poll cannot stand in for a
    /// fresh, generic Torznab request on a reused provider ID.
    pub(super) fn recent_for_client(
        &self,
        id: &str,
        since: DateTime<Utc>,
        client: &std::sync::Weak<dyn monarr_core::IndexerClient>,
    ) -> Vec<ReleaseCandidate> {
        let store = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(ring) = store
            .map
            .get(id)
            .filter(|ring| ring.generic && ring.client.as_ref().is_some_and(|c| c.ptr_eq(client)))
        else {
            return Vec::new();
        };
        ring.items
            .iter()
            .rev()
            .filter(|item| item.cached_at >= since)
            .map(|item| item.candidate.clone())
            .collect()
    }

    pub fn last_polled_at(&self, indexer_id: &str) -> Option<DateTime<Utc>> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.map.get(indexer_id).map(|r| r.last_polled_at)
    }

    /// Return recent non-expired RSS candidates since `since`, optionally filtered to `indexer_id`.
    pub fn recent_items(
        &self,
        indexer_id: Option<&str>,
        since: DateTime<Utc>,
    ) -> Vec<ReleaseCandidate> {
        let now = Utc::now();
        let ttl_cutoff = now - chrono::Duration::hours(RSS_RING_TTL_HOURS);
        let eff_since = since.max(ttl_cutoff);

        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = Vec::new();
        if let Some(id) = indexer_id {
            if let Some(ring) = guard.map.get(id) {
                for entry in ring.items.iter().rev() {
                    if entry.cached_at >= eff_since {
                        out.push(entry.candidate.clone());
                    }
                }
            }
        } else {
            for ring in guard.map.values() {
                for entry in ring.items.iter().rev() {
                    if entry.cached_at >= eff_since {
                        out.push(entry.candidate.clone());
                    }
                }
            }
        }
        out
    }
}

/// Extract a 32-byte SHA-256 fingerprint of any `authkey` query parameter from an RSS download URL
/// so secret rotation can be detected without storing plaintext credentials in memory.
pub fn extract_authkey_fingerprint(raw_url: &str) -> Option<[u8; 32]> {
    let parsed = url::Url::parse(raw_url.trim()).ok()?;
    let authkey = parsed
        .query_pairs()
        .find(|(k, _)| k.eq_ignore_ascii_case("authkey"))
        .map(|(_, v)| v.into_owned())?;
    if authkey.trim().is_empty() {
        return None;
    }
    Some(sha256_bytes(authkey.trim().as_bytes()))
}

pub(crate) fn sha256_bytes(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = data.to_vec();
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in padded.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        for (slot, delta) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *slot = slot.wrapping_add(delta);
        }
    }

    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{extract::Query, routing::get, Router};
    use monarr_core::config::IndexerKind;
    use std::collections::HashMap;
    use tokio::net::TcpListener;

    fn test_http() -> Client {
        Client::builder().no_proxy().build().unwrap()
    }

    #[tokio::test]
    async fn torrent_rss_downloads_authorized_relative_enclosure_without_feed_credentials() {
        use axum::http::{HeaderMap, Uri};
        const TORRENT: &[u8] = b"d8:announce15:https://a.test/e";
        let app = Router::new()
            .route("/feeds/recent", get(|| async { r#"<rss><channel>
                <item><title>Open sample</title>
                  <link>/page/1</link>
                  <enclosure url="../releases/open.torrent?edition=2" length="4096" type="application/x-bittorrent"/>
                  <enclosure url="/cover.jpg" length="75" type="image/jpeg"/>
                </item>
                <item><title>Unsafe alias</title><enclosure url="//other.test/1.torrent"/></item>
                <item><title>Unsafe userinfo</title><enclosure url="https://a:b@other.test/2.torrent"/></item>
                <item><title>Page only</title><link>/html/2</link></item>
            </channel></rss>"# }))
            .route("/releases/open.torrent", get(|uri: Uri, headers: HeaderMap| async move {
                assert_eq!(uri.query(), Some("edition=2"));
                assert!(!headers.contains_key("authorization"));
                assert!(!headers.contains_key("cookie"));
                assert!(!headers.contains_key("referer"));
                ([("content-type", "application/x-bittorrent")], TORRENT)
            }));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let cfg = IndexerConfig {
            id: "open-feed".into(),
            name: "Open feed".into(),
            kind: IndexerKind::TorrentRss,
            url: format!("http://{addr}/feeds/recent?apikey=feed-only"),
            enabled: true,
            ..Default::default()
        };
        let adapter = TorrentRssAdapter::new(cfg.clone(), test_http());
        let items = adapter.search(&SearchQuery::default()).await.unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(
            items[0].download_url,
            format!("http://{addr}/releases/open.torrent?edition=2")
        );
        assert_eq!(items[0].size_bytes, 4096);
        let hub = crate::IndexerHub::from_configs(
            &[cfg],
            monarr_db::Database::open_in_memory().unwrap(),
            monarr_core::EventBus::default(),
        )
        .unwrap();
        let bytes = hub
            .download_torrent_bytes(Some("open-feed"), &items[0].download_url, 4096)
            .await
            .unwrap();
        assert_eq!(bytes, TORRENT);
        server.abort();
    }

    #[test]
    fn torrent_rss_atom_prioritizes_direct_links_and_keeps_absolute_routes() {
        let origin = url::Url::parse("https://feeds.test/atom/today?token=feed-only").unwrap();
        let foreign = url::Url::parse("https://redirect.test/atom/today").unwrap();
        assert!(feed_base(&origin, &foreign).is_none());
        let base = feed_base(&origin, &origin);
        let xml = r#"<feed>
            <entry><title>Open sample</title>
                <link href="https://feeds.test/page"/>
                <link rel="alternate" href="open.torrent" type="application/x-bittorrent; charset=binary" length="200"/>
                <link rel="enclosure" href="cover.jpg" type="image/jpeg" length="30"/>
            </entry>
            <entry><title>CDN</title><link rel="enclosure" href="https://cdn.test/open.torrent"/></entry>
            <entry><title>Magnet</title><link rel="enclosure" href="magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567"/></entry>
        </feed>"#;
        let items = parse_feed_xml("feed", "Feed", xml, &[], base.as_ref()).unwrap();
        assert_eq!(items.len(), 3);
        assert_eq!(
            items[0].download_url,
            "https://feeds.test/atom/open.torrent"
        );
        assert_eq!(items[0].size_bytes, 200);
        assert_eq!(items[1].download_url, "https://cdn.test/open.torrent");
        assert!(crate::download::is_magnet_uri(&items[2].download_url));
        assert!(feed_link(r"\\other.test\release", base.as_ref()).is_none());
        assert!(feed_link("#fragment", base.as_ref()).is_none());
    }

    #[tokio::test]
    async fn torrent_rss_parses_rss2_and_atom_and_filters_by_query_text() {
        let rss_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
        <rss version="2.0" xmlns:torrent="http://xmlns.ezrss.it/0.1/" xmlns:torznab="http://torznab.com/schemas/2015/feed">
          <channel>
            <item>
              <title>Dune.Part.Two.2024.1080p.BluRay-GRP</title>
              <link>https://rss.test/item/1</link>
              <enclosure url="https://rss.test/dl/1.torrent" length="15000000000" type="application/x-bittorrent" />
              <pubDate>Tue, 14 May 2024 12:00:00 +0000</pubDate>
              <torrent:contentLength>15000000000</torrent:contentLength>
              <torrent:infoHash>ABCDEF0123456789ABCDEF0123456789ABCDEF01</torrent:infoHash>
              <torznab:attr name="seeders" value="30" />
              <torznab:attr name="downloadvolumefactor" value="0" />
            </item>
            <item>
              <title>Ubuntu.24.04.Desktop.AMD64.iso</title>
              <link>https://rss.test/dl/2.torrent</link>
              <torrent:contentLength>5000000000</torrent:contentLength>
            </item>
          </channel>
        </rss>"#;

        let atom_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
        <feed xmlns="http://www.w3.org/2005/Atom">
          <entry>
            <title>Severance.S02E01.1080p.WEB-DL</title>
            <link rel="enclosure" href="https://atom.test/dl/99.torrent" length="2500000000" />
            <published>2025-01-17T02:00:00Z</published>
          </entry>
        </feed>"#;

        let rss_xml_c = rss_xml.to_string();
        let atom_xml_c = atom_xml.to_string();
        let app = Router::new()
            .route("/rss", get(move || async move { rss_xml_c.clone() }))
            .route("/atom", get(move || async move { atom_xml_c.clone() }));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let rss_adapter = TorrentRssAdapter::new(
            IndexerConfig {
                id: "my-rss".into(),
                name: "My RSS".into(),
                kind: IndexerKind::TorrentRss,
                url: format!("http://{addr}/rss"),
                ..Default::default()
            },
            test_http(),
        );
        assert_eq!(rss_adapter.kind_label(), "torrent_rss");

        let filtered = rss_adapter
            .search(&SearchQuery {
                text: Some("dune two".into()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].title, "Dune.Part.Two.2024.1080p.BluRay-GRP");
        assert_eq!(filtered[0].download_url, "https://rss.test/dl/1.torrent");
        assert_eq!(
            filtered[0].info_hash.as_deref(),
            Some("abcdef0123456789abcdef0123456789abcdef01")
        );
        assert_eq!(filtered[0].size_bytes, 15_000_000_000);
        assert_eq!(filtered[0].seeders, Some(30));
        assert!(filtered[0].is_freeleech);
        assert!(filtered[0].published_at.is_some());

        let atom_adapter = TorrentRssAdapter::new(
            IndexerConfig {
                id: "my-atom".into(),
                name: "My Atom".into(),
                kind: IndexerKind::TorrentRss,
                url: format!("http://{addr}/atom"),
                ..Default::default()
            },
            test_http(),
        );
        let atom_res = atom_adapter.search(&SearchQuery::default()).await.unwrap();
        assert_eq!(atom_res.len(), 1);
        assert_eq!(atom_res[0].title, "Severance.S02E01.1080p.WEB-DL");
        assert_eq!(atom_res[0].download_url, "https://atom.test/dl/99.torrent");
        assert_eq!(atom_res[0].size_bytes, 2_500_000_000);
        assert!(atom_res[0].published_at.is_some());
        assert!(atom_adapter
            .test_connection()
            .await
            .unwrap()
            .contains("1 items"));
    }

    #[tokio::test]
    async fn nyaa_adapter_queries_and_parses_nyaa_namespace() {
        let app = Router::new().route(
            "/",
            get(|Query(params): Query<HashMap<String, String>>| async move {
                assert_eq!(params.get("page").map(String::as_str), Some("rss"));
                assert_eq!(params.get("q").map(String::as_str), Some("Frieren"));
                assert_eq!(params.get("c").map(String::as_str), Some("1_2"));
                r#"<?xml version="1.0" encoding="UTF-8"?>
                <rss version="2.0" xmlns:nyaa="https://nyaa.si/xmlns/nyaa">
                  <channel>
                    <item>
                      <title>[SubsPlease] Sousou no Frieren - 01 (1080p) [ABC12345].mkv</title>
                      <link>https://nyaa.si/download/1723456.torrent</link>
                      <pubDate>Fri, 29 Sep 2023 15:30:00 -0000</pubDate>
                      <nyaa:seeders>412</nyaa:seeders>
                      <nyaa:leechers>19</nyaa:leechers>
                      <nyaa:size>1.4 GiB</nyaa:size>
                      <nyaa:infoHash>FEDCBA9876543210FEDCBA9876543210FEDCBA98</nyaa:infoHash>
                      <nyaa:trusted>Yes</nyaa:trusted>
                    </item>
                  </channel>
                </rss>"#
            }),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let adapter = NyaaAdapter::new(
            IndexerConfig {
                id: "nyaa".into(),
                name: "Nyaa.si".into(),
                kind: IndexerKind::Nyaa,
                url: format!("http://{addr}"),
                categories: vec![5070],
                ..Default::default()
            },
            test_http(),
        );
        assert_eq!(adapter.kind_label(), "nyaa");

        let items = adapter
            .search(&SearchQuery {
                text: Some("Frieren".into()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(items.len(), 1);
        let item = &items[0];
        assert_eq!(
            item.title,
            "[SubsPlease] Sousou no Frieren - 01 (1080p) [ABC12345].mkv"
        );
        assert_eq!(
            item.download_url,
            "https://nyaa.si/download/1723456.torrent"
        );
        assert_eq!(item.seeders, Some(412));
        assert_eq!(item.leechers, Some(19));
        assert_eq!(
            item.info_hash.as_deref(),
            Some("fedcba9876543210fedcba9876543210fedcba98")
        );
        assert_eq!(item.size_bytes, 1_503_238_554);
        assert_eq!(item.categories, vec![5070]);
        assert_eq!(
            item.extra.get("nyaa_trusted").map(String::as_str),
            Some("Yes")
        );
        assert!(item.published_at.is_some());
    }

    #[tokio::test]
    async fn rss_intake_isolates_shared_guid_title_preserves_walk_continuity_and_recovers_after_failure(
    ) {
        use crate::{torznab::TorznabApiRequest, IndexerHub};
        use axum::http::StatusCode;
        use monarr_core::{EventBus, IndexerSearchIntent, MonarrEvent};
        use monarr_db::Database;
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };

        struct DbDirCleanup(std::path::PathBuf);
        impl Drop for DbDirCleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        let mode_a = Arc::new(AtomicUsize::new(0));
        let mode_b = Arc::new(AtomicUsize::new(0));
        let hits_a = Arc::new(AtomicUsize::new(0));
        let hits_b = Arc::new(AtomicUsize::new(0));

        let mode_a_c = Arc::clone(&mode_a);
        let mode_b_c = Arc::clone(&mode_b);
        let hits_a_c = Arc::clone(&hits_a);
        let hits_b_c = Arc::clone(&hits_b);

        let shared_feed = |prefix: &str| {
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
                <rss version="2.0">
                  <channel>
                    <item>
                      <title>Shared.Release.S01E01.1080p</title>
                      <guid isPermaLink="false">shared-guid-1</guid>
                      <link>https://rss.test/{prefix}/1.torrent</link>
                      <pubDate>Tue, 14 May 2024 12:00:00 +0000</pubDate>
                    </item>
                    <item>
                      <title>Shared.Release.S01E02.1080p</title>
                      <guid isPermaLink="false">shared-guid-2</guid>
                      <link>https://rss.test/{prefix}/2.torrent</link>
                      <pubDate>Tue, 14 May 2024 11:00:00 +0000</pubDate>
                    </item>
                  </channel>
                </rss>"#
            )
        };

        let app = Router::new()
            .route(
                "/feed-a",
                get(move || {
                    let m = mode_a_c.load(Ordering::SeqCst);
                    hits_a_c.fetch_add(1, Ordering::SeqCst);
                    let body = if m == 0 {
                        shared_feed("a")
                    } else {
                        r#"<?xml version="1.0" encoding="UTF-8"?><rss version="2.0"><channel></channel></rss>"#.to_string()
                    };
                    let etag = if m == 0 { "\"v1\"" } else { "\"v2\"" };
                    async move { (StatusCode::OK, [("etag", etag)], body) }
                }),
            )
            .route(
                "/feed-b",
                get(move || {
                    let m = mode_b_c.load(Ordering::SeqCst);
                    hits_b_c.fetch_add(1, Ordering::SeqCst);
                    let body = shared_feed("b");
                    async move {
                        if m == 1 {
                            (StatusCode::INTERNAL_SERVER_ERROR, [("etag", "\"err\"")], String::new())
                        } else {
                            (StatusCode::OK, [("etag", "\"v3\"")], body)
                        }
                    }
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let dir = std::env::temp_dir().join(format!("monarr-rss-p03-{}", Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let _cleanup = DbDirCleanup(dir.clone());
        let db_path = dir.join("rss.db");

        let cfg_a = IndexerConfig {
            id: "rss-a".into(),
            name: "RSS A".into(),
            kind: IndexerKind::TorrentRss,
            url: format!("http://{addr}/feed-a"),
            enabled: true,
            burst: 30,
            requests_per_minute: 120,
            ..Default::default()
        };
        let cfg_b = IndexerConfig {
            id: "rss-b".into(),
            name: "RSS B".into(),
            kind: IndexerKind::TorrentRss,
            url: format!("http://{addr}/feed-b"),
            enabled: true,
            burst: 30,
            requests_per_minute: 120,
            ..Default::default()
        };

        let db = Database::open(&db_path).unwrap();
        let events = EventBus::default();
        let mut rx = events.subscribe();
        let hub = IndexerHub::from_configs(&[cfg_a.clone(), cfg_b.clone()], db, events).unwrap();
        let svc = hub.torznab_service();

        // 1. Page continuity for rss-a across changed feed validator / empty refresh.
        let req0 = TorznabApiRequest {
            t: Some("search".into()),
            limit: Some(1),
            offset: Some(0),
            apikey: Some("secret-scope".into()),
            ..Default::default()
        };
        let page0 = svc
            .handle_api_request_with_walk("rss-a", &req0, "", None, Some("rss_walk_a"))
            .await;
        assert_eq!(page0.status_code, 200);
        assert_eq!(page0.body.matches("<item>").count(), 1);
        assert!(page0.body.contains("Shared.Release.S01E01.1080p"));
        assert_eq!(hits_a.load(Ordering::SeqCst), 1);

        // Upstream validator changes and feed becomes empty; walk page 1 still serves pinned item 2.
        mode_a.store(1, Ordering::SeqCst);
        let req1 = TorznabApiRequest {
            t: Some("search".into()),
            limit: Some(1),
            offset: Some(1),
            apikey: Some("secret-scope".into()),
            ..Default::default()
        };
        let page1 = svc
            .handle_api_request_with_walk("rss-a", &req1, "", None, Some("rss_walk_a"))
            .await;
        assert_eq!(page1.status_code, 200);
        assert_eq!(page1.body.matches("<item>").count(), 1);
        assert!(page1.body.contains("Shared.Release.S01E02.1080p"));
        assert_eq!(hits_a.load(Ordering::SeqCst), 1);

        // 2. Transient response failure on rss-b does not advance poll timestamp or pin empty page.
        mode_b.store(1, Ordering::SeqCst);
        let failed = svc
            .handle_api_request_with_walk("rss-b", &req0, "", None, Some("rss_walk_b"))
            .await;
        assert_eq!(failed.status_code, 502);
        assert!(hub.rss_ring.last_polled_at("rss-b").is_none());
        assert!(hub
            .recent_rss_items(Some("rss-b"), Utc::now() - chrono::Duration::hours(1))
            .await
            .is_empty());

        // Recover rss-b and retry the same walk: succeeds, isolates shared GUID/title from rss-a.
        mode_b.store(0, Ordering::SeqCst);
        let recovered0 = svc
            .handle_api_request_with_walk("rss-b", &req0, "", None, Some("rss_walk_b"))
            .await;
        assert_eq!(recovered0.status_code, 200);
        assert_eq!(recovered0.body.matches("<item>").count(), 1);
        assert!(recovered0.body.contains("Shared.Release.S01E01.1080p"));
        assert!(hub.rss_ring.last_polled_at("rss-b").is_some());

        let recovered1 = svc
            .handle_api_request_with_walk("rss-b", &req1, "", None, Some("rss_walk_b"))
            .await;
        assert_eq!(recovered1.status_code, 200);
        assert_eq!(recovered1.body.matches("<item>").count(), 1);
        assert!(recovered1.body.contains("Shared.Release.S01E02.1080p"));
        assert_eq!(hits_b.load(Ordering::SeqCst), 2);

        let since = Utc::now() - chrono::Duration::hours(1);
        let items_a = hub.recent_rss_items(Some("rss-a"), since).await;
        let items_b = hub.recent_rss_items(Some("rss-b"), since).await;
        assert_eq!(items_a.len(), 2);
        assert_eq!(items_b.len(), 2);
        assert_ne!(items_a[0].id, items_b[0].id);

        // Re-recording the exact original fixture page in wire order for rss-b
        // produces 0 new items (no duplicate accepted item).
        let raw_a =
            TorrentRssAdapter::parse_rss_or_atom("rss-a", "RSS A", &shared_feed("a")).unwrap();
        let raw_b =
            TorrentRssAdapter::parse_rss_or_atom("rss-b", "RSS B", &shared_feed("b")).unwrap();
        let (dup_new, rotated) = hub.rss_ring.record_poll("rss-b", &raw_b);
        assert_eq!(dup_new, 0);
        assert!(!rotated);
        assert_eq!(hub.recent_rss_items(Some("rss-b"), since).await.len(), 2);

        let mut polled_events = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            if let MonarrEvent::IndexerRssPolled {
                indexer_id,
                new_items,
            } = ev
            {
                polled_events.push((indexer_id, new_items));
            }
        }
        assert!(polled_events.contains(&("rss-a".to_string(), 2)));
        assert!(polled_events.contains(&("rss-b".to_string(), 2)));

        // 3. Reopen DB and IndexerHub, then verify RssSync intake & dedup still work cleanly.
        drop(svc);
        drop(hub);
        mode_a.store(0, Ordering::SeqCst);
        let db2 = Database::open(&db_path).unwrap();
        let hub2 = IndexerHub::from_configs(&[cfg_a, cfg_b], db2, EventBus::default()).unwrap();
        hub2.hydrate_from_db().await.unwrap();
        let report = hub2
            .search_with_intent(&SearchQuery::default(), IndexerSearchIntent::RssSync)
            .await;
        assert!(report.errors.is_empty());
        assert_eq!(report.results.len(), 4);
        let items_a2 = hub2.recent_rss_items(Some("rss-a"), since).await;
        let items_b2 = hub2.recent_rss_items(Some("rss-b"), since).await;
        assert_eq!(items_a2.len(), 2);
        assert_eq!(items_b2.len(), 2);
        assert_eq!(hub2.rss_ring.record_poll("rss-a", &raw_a), (0, false));
        assert_eq!(hub2.rss_ring.record_poll("rss-b", &raw_b), (0, false));
    }

    #[test]
    fn rss_ring_record_poll_dedups_after_scoped_poll_and_detects_authkey_rotation() {
        let ring = RssRingCache::new();
        let client: std::sync::Arc<dyn IndexerClient> =
            std::sync::Arc::new(TorrentRssAdapter::new(
                IndexerConfig {
                    id: "rss-b".into(),
                    name: "RSS B".into(),
                    kind: IndexerKind::TorrentRss,
                    url: "https://rss.test/feed-b".into(),
                    ..Default::default()
                },
                test_http(),
            ));
        let xml_v1 = r#"<?xml version="1.0" encoding="UTF-8"?>
        <rss version="2.0"><channel>
          <item>
            <title>Release.One.1080p</title>
            <guid isPermaLink="false">g1</guid>
            <link>https://rss.test/dl/1.torrent?authkey=oldkey</link>
          </item>
          <item>
            <title>Release.Two.1080p</title>
            <guid isPermaLink="false">g2</guid>
            <link>https://rss.test/dl/2.torrent?authkey=oldkey</link>
          </item>
        </channel></rss>"#;
        let items_v1 = TorrentRssAdapter::parse_rss_or_atom("rss-b", "RSS B", xml_v1).unwrap();

        assert_eq!(
            ring.record_scoped_poll(
                "rss-b",
                &items_v1,
                Some(std::sync::Arc::downgrade(&client)),
                true,
            ),
            (2, false)
        );
        assert_eq!(ring.record_poll("rss-b", &items_v1), (0, false));

        let xml_v2 = xml_v1.replace("authkey=oldkey", "authkey=newkey");
        let items_v2 = TorrentRssAdapter::parse_rss_or_atom("rss-b", "RSS B", &xml_v2).unwrap();
        assert_eq!(ring.record_poll("rss-b", &items_v2), (2, true));
    }

    #[test]
    fn feed_xml_preserves_and_normalizes_p10_p11_metadata_extra_without_conflict_overwrite() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
        <rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed" xmlns:newznab="http://www.newznab.com/schemas/2010/feeds/attributes/">
          <channel>
            <item>
              <title>Artist - Album (2024) [FLAC]</title>
              <guid isPermaLink="false">music-1</guid>
              <link>https://rss.test/dl/music-1.torrent</link>
              <torznab:attr name="musicbrainz_recording_id" value="550E8400-E29B-41D4-A716-446655440000" />
              <torznab:attr name="recording_id" value="550e8400-e29b-41d4-a716-446655440000" />
              <torznab:attr name="musicbrainz_track_id" value="11111111-2222-3333-4444-555555555555" />
              <torznab:attr name="trackid" value="987654" />
              <torznab:attr name="foreign_release_id" value="aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee" />
              <torznab:attr name="musicbrainz_release_id" value="ffffffff-bbbb-cccc-dddd-eeeeeeeeeeee" />
              <torznab:attr name="release_id" value="424242" />
              <torznab:attr name="release_group_id" value="99999999-8888-7777-6666-555555555555" />
              <torznab:attr name="artist_id" value="77777777-6666-5555-4444-333333333333" />
              <torznab:attr name="album_id" value="66666666-5555-4444-3333-222222222222" />
              <torznab:attr name="media" value="  CD  " />
              <torznab:attr name="lang" value="EN" />
              <torznab:attr name="format" value="FLAC" />
            </item>
            <item>
              <title>Example Book Edition [EPUB]</title>
              <guid isPermaLink="false">book-1</guid>
              <link>https://rss.test/dl/book-1.nzb</link>
              <newznab:attr name="isbn-13" value="978-0-306-40615-7" />
              <newznab:attr name="edition_asin" value="b08n5wrwnw" />
              <newznab:attr name="medium" value="Digital" />
              <newznab:attr name="language" value="en-US" />
              <newznab:attr name="recording_id" value="not-a-uuid" />
              <newznab:attr name="recording_id" value="550e8400-e29b-41d4-a716-446655440000" />
              <newznab:attr name="foreign_track_id" value="00000000-0000-0000-0000-000000000000" />
              <newznab:attr name="isbn10" value="0306406159" />
              <newznab:attr name="asin" value="BAD" />
            </item>
            <item>
              <title>Clean Book Edition [EPUB]</title>
              <guid isPermaLink="false">book-2</guid>
              <link>https://rss.test/dl/book-2.nzb</link>
              <newznab:attr name="isbn-13" value="978-0-306-40615-7" />
              <newznab:attr name="edition_asin" value="b08n5wrwnw" />
              <newznab:attr name="medium" value="Digital" />
              <newznab:attr name="language" value="en-US" />
            </item>
          </channel>
        </rss>"#;

        let items = TorrentRssAdapter::parse_rss_or_atom("p10-p11", "P10 P11", xml).unwrap();
        assert_eq!(items.len(), 3);

        let music = &items[0];
        assert_eq!(
            music.extra.get("recording_id").map(String::as_str),
            Some("550e8400-e29b-41d4-a716-446655440000")
        );
        assert_eq!(
            music.extra.get("foreign_track_id").map(String::as_str),
            Some("11111111-2222-3333-4444-555555555555")
        );
        assert_eq!(
            music.extra.get("trackid").map(String::as_str),
            Some("987654")
        );
        assert_eq!(music.extra.get("foreign_release_id"), None);
        assert_eq!(
            music
                .extra
                .get("conflict_foreign_release_id")
                .map(String::as_str),
            Some("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee,ffffffff-bbbb-cccc-dddd-eeeeeeeeeeee")
        );
        assert_eq!(
            music.extra.get("release_id").map(String::as_str),
            Some("424242")
        );
        assert_eq!(
            music.extra.get("release_group_id").map(String::as_str),
            Some("99999999-8888-7777-6666-555555555555")
        );
        assert_eq!(
            music.extra.get("artist_id").map(String::as_str),
            Some("77777777-6666-5555-4444-333333333333")
        );
        assert_eq!(
            music.extra.get("album_id").map(String::as_str),
            Some("66666666-5555-4444-3333-222222222222")
        );
        assert_eq!(music.extra.get("medium").map(String::as_str), Some("cd"));
        assert_eq!(music.extra.get("language").map(String::as_str), Some("en"));
        assert_eq!(music.extra.get("format").map(String::as_str), Some("FLAC"));

        let book = &items[1];
        assert_eq!(book.extra.get("isbn"), None);
        assert!(book.extra.contains_key("conflict_isbn"));
        assert_eq!(book.extra.get("asin"), None);
        assert!(book.extra.contains_key("conflict_asin"));
        assert_eq!(
            book.extra.get("medium").map(String::as_str),
            Some("digital")
        );
        assert_eq!(
            book.extra.get("language").map(String::as_str),
            Some("en-us")
        );
        assert_eq!(book.extra.get("recording_id"), None);
        assert!(book.extra.contains_key("conflict_recording_id"));
        assert_eq!(book.extra.get("foreign_track_id"), None);
        assert!(book.extra.contains_key("conflict_foreign_track_id"));

        let clean_book = &items[2];
        assert_eq!(
            clean_book.extra.get("isbn").map(String::as_str),
            Some("9780306406157")
        );
        assert_eq!(
            clean_book.extra.get("asin").map(String::as_str),
            Some("B08N5WRWNW")
        );
        assert_eq!(
            clean_book.extra.get("medium").map(String::as_str),
            Some("digital")
        );
        assert_eq!(
            clean_book.extra.get("language").map(String::as_str),
            Some("en-us")
        );
    }

    #[test]
    fn rss_ring_cache_dedup_index_tracks_eviction_and_reinsertion() {
        let cache = RssRingCache::new();
        let make_cand = |id: &str| ReleaseCandidate {
            id: id.to_string(),
            indexer_id: "idx-1".to_string(),
            indexer_name: "Idx".to_string(),
            title: format!("Release {id}"),
            download_url: "https://example.test/t.torrent".to_string(),
            info_hash: None,
            size_bytes: 100,
            seeders: Some(1),
            leechers: Some(0),
            is_freeleech: false,
            download_volume_factor: 1.0,
            upload_volume_factor: 1.0,
            published_at: None,
            categories: vec![],
            imdb_id: None,
            tmdb_id: None,
            tvdb_id: None,
            protocol: "torrent".to_string(),
            extra: BTreeMap::new(),
        };
        let batch: Vec<_> = (0..MAX_RSS_ITEMS_PER_INDEXER)
            .map(|i| make_cand(&format!("item-{i}")))
            .collect();
        let (added, _) = cache.record_poll("idx-1", &batch);
        assert_eq!(added, MAX_RSS_ITEMS_PER_INDEXER);
        let (dup, _) = cache.record_poll("idx-1", &batch);
        assert_eq!(dup, 0);

        // Evict item-0 and verify it can be re-inserted cleanly once evicted from dedup_keys.
        let (evict_added, _) = cache.record_poll("idx-1", &[make_cand("item-overflow")]);
        assert_eq!(evict_added, 1);
        let (reinserted, _) = cache.record_poll("idx-1", &[make_cand("item-0")]);
        assert_eq!(reinserted, 1);
    }
}
