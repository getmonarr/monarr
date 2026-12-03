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
        let resp = self.http.get(url).send().await.map_err(|e| MonarrError::Indexer {
            indexer: self.cfg.id.clone(),
            message: format!("request failed ({}): {e}", redact_url_secrets(url)),
        })?;
        if !resp.status().is_success() {
            return Err(MonarrError::Indexer {
                indexer: self.cfg.id.clone(),
                message: format!("HTTP {} from {}", resp.status(), redact_url_secrets(url)),
            });
        }
        let body = resp.text().await.map_err(|e| MonarrError::Indexer {
            indexer: self.cfg.id.clone(),
            message: e.to_string(),
        })?;

        let mut items = Self::parse_rss_or_atom(&self.cfg.id, &self.cfg.name, &body)?;
        if let Some(filter_text) = query.text.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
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
        let resp = self.http.get(url).send().await.map_err(|e| MonarrError::Indexer {
            indexer: self.cfg.id.clone(),
            message: format!("request failed ({}): {e}", redact_url_secrets(url)),
        })?;
        if !resp.status().is_success() {
            return Err(MonarrError::Indexer {
                indexer: self.cfg.id.clone(),
                message: format!("HTTP {} from {}", resp.status(), redact_url_secrets(url)),
            });
        }
        let body = resp.text().await.map_err(|e| MonarrError::Indexer {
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
            if let Some(text) = query.text.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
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
        let resp = self.http.get(&url).send().await.map_err(|e| MonarrError::Indexer {
            indexer: self.cfg.id.clone(),
            message: format!("request failed ({}): {e}", redact_url_secrets(&url)),
        })?;
        if !resp.status().is_success() {
            return Err(MonarrError::Indexer {
                indexer: self.cfg.id.clone(),
                message: format!("HTTP {} from {}", resp.status(), redact_url_secrets(&url)),
            });
        }
        let body = resp.text().await.map_err(|e| MonarrError::Indexer {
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
                        let leechers = state.leechers.or_else(|| match (state.peers, state.seeders) {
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
        assert!(atom_adapter.test_connection().await.unwrap().contains("1 items"));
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
