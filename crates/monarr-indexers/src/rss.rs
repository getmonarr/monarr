use async_trait::async_trait;
use chrono::{DateTime, Utc};
use monarr_core::config::IndexerConfig;
use monarr_core::{
    redact_url_secrets, IndexerClient, MonarrError, ReleaseCandidate, Result, SearchQuery,
};
use quick_xml::events::{BytesStart, Event as XmlEvent};
use quick_xml::Reader;
use reqwest::Client;
use std::collections::BTreeMap;
use uuid::Uuid;

const NYAA_DEFAULT_BASE_URL: &str = "https://nyaa.si";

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
        parse_feed_xml(indexer_id, indexer_name, xml, &[])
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
        let resp = self
            .http
            .get(url)
            .send()
            .await
            .map_err(|e| MonarrError::Indexer {
                indexer: self.cfg.id.clone(),
                message: format!("request failed ({}): {e}", redact_url_secrets(url)),
            })?;
        if !resp.status().is_success() {
            return Err(MonarrError::Indexer {
                indexer: self.cfg.id.clone(),
                message: format!("HTTP {} from {}", resp.status(), redact_url_secrets(url)),
            });
        }
        let body = crate::read_bounded_text(resp, crate::MAX_INDEXER_RESPONSE_BYTES)
            .await
            .map_err(|e| MonarrError::Indexer {
                indexer: self.cfg.id.clone(),
                message: e.to_string(),
            })?;

        let mut items = Self::parse_rss_or_atom(&self.cfg.id, &self.cfg.name, &body)?;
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
        let url = self.cfg.url.trim();
        if url.is_empty() {
            return Err(MonarrError::Config(format!(
                "TorrentRss indexer '{}' requires a non-empty url",
                self.cfg.id
            )));
        }
        let resp = self
            .http
            .get(url)
            .send()
            .await
            .map_err(|e| MonarrError::Indexer {
                indexer: self.cfg.id.clone(),
                message: format!("request failed ({}): {e}", redact_url_secrets(url)),
            })?;
        if !resp.status().is_success() {
            return Err(MonarrError::Indexer {
                indexer: self.cfg.id.clone(),
                message: format!("HTTP {} from {}", resp.status(), redact_url_secrets(url)),
            });
        }
        let body = crate::read_bounded_text(resp, crate::MAX_INDEXER_RESPONSE_BYTES)
            .await
            .map_err(|e| MonarrError::Indexer {
                indexer: self.cfg.id.clone(),
                message: e.to_string(),
            })?;
        let items = Self::parse_rss_or_atom(&self.cfg.id, &self.cfg.name, &body)?;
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
        parse_feed_xml(indexer_id, indexer_name, xml, default_categories)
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
        let resp = self
            .http
            .get(&url)
            .send()
            .await
            .map_err(|e| MonarrError::Indexer {
                indexer: self.cfg.id.clone(),
                message: format!("request failed ({}): {e}", redact_url_secrets(&url)),
            })?;
        if !resp.status().is_success() {
            return Err(MonarrError::Indexer {
                indexer: self.cfg.id.clone(),
                message: format!("HTTP {} from {}", resp.status(), redact_url_secrets(&url)),
            });
        }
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
        Self::parse_nyaa_xml(&self.cfg.id, &self.cfg.name, &default_cats, &body)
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
    enclosure_url: String,
    atom_enclosure_url: String,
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
    text_buf: String,
}

impl FeedItemState {
    fn reset(&mut self) {
        self.title.clear();
        self.enclosure_url.clear();
        self.atom_enclosure_url.clear();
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
        self.text_buf.clear();
    }
}

fn split_tag_name(raw: &[u8]) -> (String, String) {
    let full = String::from_utf8_lossy(raw);
    match full.rsplit_once(':') {
        Some((ns, local)) => (ns.to_ascii_lowercase(), local.to_ascii_lowercase()),
        None => (String::new(), full.to_ascii_lowercase()),
    }
}

fn attr_value(attr: &quick_xml::events::attributes::Attribute<'_>) -> String {
    attr.normalized_value(quick_xml::XmlVersion::Implicit1_0)
        .map(|s| s.into_owned())
        .unwrap_or_else(|_| String::from_utf8_lossy(attr.value.as_ref()).to_string())
}

fn handle_feed_element_attrs(e: &BytesStart<'_>, local: &str, state: &mut FeedItemState) {
    if local == "enclosure" {
        for attr in e.attributes().flatten() {
            let k = String::from_utf8_lossy(attr.key.as_ref()).to_ascii_lowercase();
            let v = attr_value(&attr);
            if k == "url" && !v.is_empty() {
                state.enclosure_url = v;
            } else if k == "length" {
                if let Ok(len) = v.parse::<u64>() {
                    if len > 0 {
                        state.size_bytes = len;
                    }
                }
            }
        }
    } else if local == "link" {
        let mut href = String::new();
        let mut rel = String::new();
        let mut length: Option<u64> = None;
        for attr in e.attributes().flatten() {
            let k = String::from_utf8_lossy(attr.key.as_ref()).to_ascii_lowercase();
            let v = attr_value(&attr);
            match k.as_str() {
                "href" => href = v,
                "rel" => rel = v.to_ascii_lowercase(),
                "length" => length = v.parse::<u64>().ok(),
                _ => {}
            }
        }
        if !href.is_empty() {
            if rel == "enclosure" {
                state.atom_enclosure_url = href;
                if let Some(len) = length.filter(|&l| l > 0) {
                    state.size_bytes = len;
                }
            } else if state.atom_link_url.is_empty() {
                state.atom_link_url = href;
            }
        }
    } else if local == "attr" {
        let mut k_name = String::new();
        let mut k_val = String::new();
        for attr in e.attributes().flatten() {
            let k = String::from_utf8_lossy(attr.key.as_ref()).to_ascii_lowercase();
            let v = attr_value(&attr);
            if k == "name" {
                k_name = v.to_ascii_lowercase();
            } else if k == "value" {
                k_val = v;
            }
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
                state.extra.insert(other.to_string(), k_val);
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

fn parse_feed_xml(
    indexer_id: &str,
    indexer_name: &str,
    xml: &str,
    default_categories: &[u32],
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
                    let final_link = if !state.enclosure_url.is_empty() {
                        state.enclosure_url.clone()
                    } else if !state.atom_enclosure_url.is_empty() {
                        state.atom_enclosure_url.clone()
                    } else if !state.link_text.trim().is_empty() {
                        state.link_text.trim().to_string()
                    } else {
                        state.atom_link_url.clone()
                    };

                    if !state.title.trim().is_empty() && !final_link.is_empty() {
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
                        results.push(ReleaseCandidate {
                            id: Uuid::new_v4().to_string(),
                            indexer_id: indexer_id.to_string(),
                            indexer_name: indexer_name.to_string(),
                            title: state.title.trim().to_string(),
                            download_url: final_link,
                            info_hash: state.info_hash.clone(),
                            size_bytes: state.size_bytes,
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
    items: std::collections::VecDeque<CachedRssEntry>,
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
        let now = Utc::now();
        let cutoff = now - chrono::Duration::hours(RSS_RING_TTL_HOURS);
        let new_fp = items
            .iter()
            .find_map(|c| extract_authkey_fingerprint(&c.download_url));

        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut ring = guard
            .map
            .remove(indexer_id)
            .unwrap_or_else(|| IndexerRssRing {
                items: std::collections::VecDeque::with_capacity(MAX_RSS_ITEMS_PER_INDEXER),
                last_polled_at: now,
                authkey_fingerprint: None,
            });

        while let Some(front) = ring.items.front() {
            if front.cached_at < cutoff {
                ring.items.pop_front();
            } else {
                break;
            }
        }

        let authkey_rotated = match (ring.authkey_fingerprint, new_fp) {
            (Some(old_fp), Some(cur_fp)) => old_fp != cur_fp,
            _ => false,
        };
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
            if ring.items.iter().any(|e| e.dedup_key == dedup_key) {
                continue;
            }
            if ring.items.len() >= MAX_RSS_ITEMS_PER_INDEXER {
                ring.items.pop_front();
            }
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

fn sha256_bytes(data: &[u8]) -> [u8; 32] {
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

    for chunk in padded.chunks_exact(64) {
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
}
