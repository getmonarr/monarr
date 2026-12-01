use async_trait::async_trait;
use chrono::{DateTime, Utc};
use futures::future::join_all;
use monarr_core::config::{IndexerConfig, IndexerKind};
use monarr_core::{
    redact_url_secrets, EventBus, IndexerClient, Module, ModuleId, MonarrError, MonarrEvent,
    ReleaseCandidate, Result, SearchQuery,
};
use monarr_db::Database;
use monarr_kernel::{CircuitBreaker, TokenBucket};
use quick_xml::events::Event as XmlEvent;
use quick_xml::Reader;
use reqwest::Client;
use serde::Serialize;
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};
use uuid::Uuid;

// ---- Torznab / Newznab Adapter ----

pub struct TorznabAdapter {
    cfg: IndexerConfig,
    http: Client,
}

impl TorznabAdapter {
    pub fn new(cfg: IndexerConfig, http: Client) -> Self {
        Self { cfg, http }
    }

    fn build_search_url(&self, query: &SearchQuery) -> Result<String> {
        let mut parsed = url::Url::parse(&self.cfg.url).map_err(|e| MonarrError::Indexer {
            indexer: self.cfg.id.clone(),
            message: format!("invalid indexer url: {e}"),
        })?;

        let t_param = if query.imdb_id.is_some() || query.tmdb_id.is_some() {
            "movie"
        } else if query.tvdb_id.is_some() || query.season.is_some() {
            "tvsearch"
        } else {
            "search"
        };

        {
            let mut qp = parsed.query_pairs_mut();
            qp.append_pair("t", t_param);
            if let Some(key) = &self.cfg.api_key {
                if !key.is_empty() {
                    qp.append_pair("apikey", key.expose_secret());
                }
            }
            if let Some(q) = &query.text {
                if !q.trim().is_empty() {
                    qp.append_pair("q", q.trim());
                }
            }
            if let Some(imdb) = &query.imdb_id {
                qp.append_pair("imdbid", imdb.trim_start_matches("tt"));
            }
            if let Some(tmdb) = query.tmdb_id {
                qp.append_pair("tmdbid", &tmdb.to_string());
            }
            if let Some(tvdb) = query.tvdb_id {
                qp.append_pair("tvdbid", &tvdb.to_string());
            }
            if let Some(season) = query.season {
                qp.append_pair("season", &season.to_string());
            }
            if let Some(ep) = query.episode {
                qp.append_pair("ep", &ep.to_string());
            }
            let cats = if !query.categories.is_empty() {
                &query.categories
            } else {
                &self.cfg.categories
            };
            if !cats.is_empty() {
                let joined = cats
                    .iter()
                    .map(|c| c.to_string())
                    .collect::<Vec<_>>()
                    .join(",");
                qp.append_pair("cat", &joined);
            }
            if let Some(limit) = query.limit {
                qp.append_pair("limit", &limit.to_string());
            }
        }
        Ok(parsed.to_string())
    }

    pub fn parse_torznab_xml(
        indexer_id: &str,
        indexer_name: &str,
        protocol: &str,
        xml: &str,
    ) -> Result<Vec<ReleaseCandidate>> {
        let mut reader = Reader::from_str(xml);
        reader.config_mut().trim_text(true);

        let mut results = Vec::new();
        let mut in_item = false;
        let mut current_tag = String::new();
        let mut cur_title = String::new();
        let mut cur_link = String::new();
        let mut cur_size: u64 = 0;
        let mut cur_pub_date: Option<DateTime<Utc>> = None;
        let mut cur_seeders: Option<u32> = None;
        let mut cur_peers: Option<u32> = None;
        let mut cur_info_hash: Option<String> = None;
        let mut cur_imdb: Option<String> = None;
        let mut cur_tmdb: Option<u64> = None;
        let mut cur_tvdb: Option<u64> = None;
        let mut cur_dl_factor: f64 = 1.0;
        let mut cur_ul_factor: f64 = 1.0;
        let mut cur_cats: Vec<u32> = Vec::new();
        let mut cur_extra: BTreeMap<String, String> = BTreeMap::new();

        let reset_item = |title: &mut String,
                          link: &mut String,
                          size: &mut u64,
                          pub_date: &mut Option<DateTime<Utc>>,
                          seeders: &mut Option<u32>,
                          peers: &mut Option<u32>,
                          info_hash: &mut Option<String>,
                          imdb: &mut Option<String>,
                          tmdb: &mut Option<u64>,
                          tvdb: &mut Option<u64>,
                          dl_f: &mut f64,
                          ul_f: &mut f64,
                          cats: &mut Vec<u32>,
                          extra: &mut BTreeMap<String, String>| {
            title.clear();
            link.clear();
            *size = 0;
            *pub_date = None;
            *seeders = None;
            *peers = None;
            *info_hash = None;
            *imdb = None;
            *tmdb = None;
            *tvdb = None;
            *dl_f = 1.0;
            *ul_f = 1.0;
            cats.clear();
            extra.clear();
        };

        let mut buf = Vec::new();
        loop {
            match reader.read_event_into(&mut buf) {
                Ok(XmlEvent::Start(ref e)) => {
                    let name = String::from_utf8_lossy(e.name().as_ref()).to_string();
                    let local = name
                        .rsplit(':')
                        .next()
                        .unwrap_or(&name)
                        .to_ascii_lowercase();
                    if local == "item" {
                        in_item = true;
                        reset_item(
                            &mut cur_title,
                            &mut cur_link,
                            &mut cur_size,
                            &mut cur_pub_date,
                            &mut cur_seeders,
                            &mut cur_peers,
                            &mut cur_info_hash,
                            &mut cur_imdb,
                            &mut cur_tmdb,
                            &mut cur_tvdb,
                            &mut cur_dl_factor,
                            &mut cur_ul_factor,
                            &mut cur_cats,
                            &mut cur_extra,
                        );
                    } else if in_item {
                        current_tag = local;
                        Self::handle_element_attrs(
                            e,
                            &current_tag,
                            &mut cur_link,
                            &mut cur_size,
                            &mut cur_seeders,
                            &mut cur_peers,
                            &mut cur_info_hash,
                            &mut cur_imdb,
                            &mut cur_tmdb,
                            &mut cur_tvdb,
                            &mut cur_dl_factor,
                            &mut cur_ul_factor,
                            &mut cur_cats,
                            &mut cur_extra,
                        );
                    }
                }
                Ok(XmlEvent::Empty(ref e)) if in_item => {
                    let name = String::from_utf8_lossy(e.name().as_ref()).to_string();
                    let local = name
                        .rsplit(':')
                        .next()
                        .unwrap_or(&name)
                        .to_ascii_lowercase();
                    Self::handle_element_attrs(
                        e,
                        &local,
                        &mut cur_link,
                        &mut cur_size,
                        &mut cur_seeders,
                        &mut cur_peers,
                        &mut cur_info_hash,
                        &mut cur_imdb,
                        &mut cur_tmdb,
                        &mut cur_tvdb,
                        &mut cur_dl_factor,
                        &mut cur_ul_factor,
                        &mut cur_cats,
                        &mut cur_extra,
                    );
                }
                Ok(XmlEvent::Text(ref e)) if in_item => {
                    let text = String::from_utf8_lossy(e.as_ref()).trim().to_string();
                    if text.is_empty() {
                        continue;
                    }
                    match current_tag.as_str() {
                        "title" => cur_title.push_str(&text),
                        "link" if cur_link.is_empty() => cur_link = text,
                        "size" => {
                            if let Ok(sz) = text.parse::<u64>() {
                                cur_size = sz;
                            }
                        }
                        "pubdate" => {
                            if let Ok(dt) = DateTime::parse_from_rfc2822(&text) {
                                cur_pub_date = Some(dt.with_timezone(&Utc));
                            } else if let Ok(dt) = DateTime::parse_from_rfc3339(&text) {
                                cur_pub_date = Some(dt.with_timezone(&Utc));
                            }
                        }
                        _ => {}
                    }
                }
                Ok(XmlEvent::CData(ref e)) if in_item => {
                    let text = String::from_utf8_lossy(e.as_ref()).trim().to_string();
                    match current_tag.as_str() {
                        "title" => cur_title.push_str(&text),
                        "link" if cur_link.is_empty() => cur_link = text,
                        _ => {}
                    }
                }
                Ok(XmlEvent::End(ref e)) => {
                    let name = String::from_utf8_lossy(e.name().as_ref()).to_string();
                    let local = name
                        .rsplit(':')
                        .next()
                        .unwrap_or(&name)
                        .to_ascii_lowercase();
                    if local == "item" && in_item {
                        in_item = false;
                        if !cur_title.is_empty() && !cur_link.is_empty() {
                            let leechers = match (cur_peers, cur_seeders) {
                                (Some(p), Some(s)) => Some(p.saturating_sub(s)),
                                _ => None,
                            };
                            results.push(ReleaseCandidate {
                                id: Uuid::new_v4().to_string(),
                                indexer_id: indexer_id.to_string(),
                                indexer_name: indexer_name.to_string(),
                                title: cur_title.clone(),
                                download_url: cur_link.clone(),
                                info_hash: cur_info_hash.clone(),
                                size_bytes: cur_size,
                                seeders: cur_seeders,
                                leechers,
                                is_freeleech: cur_dl_factor == 0.0,
                                download_volume_factor: cur_dl_factor,
                                upload_volume_factor: cur_ul_factor,
                                published_at: cur_pub_date,
                                categories: cur_cats.clone(),
                                imdb_id: cur_imdb.clone(),
                                tmdb_id: cur_tmdb,
                                tvdb_id: cur_tvdb,
                                protocol: protocol.to_string(),
                                extra: cur_extra.clone(),
                            });
                        }
                    }
                    current_tag.clear();
                }
                Ok(XmlEvent::Eof) => break,
                Err(e) => {
                    return Err(MonarrError::Parse(format!(
                        "torznab xml parse failed for {indexer_id}: {e}"
                    )));
                }
                _ => {}
            }
            buf.clear();
        }
        Ok(results)
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_element_attrs(
        e: &quick_xml::events::BytesStart<'_>,
        local_tag: &str,
        cur_link: &mut String,
        cur_size: &mut u64,
        cur_seeders: &mut Option<u32>,
        cur_peers: &mut Option<u32>,
        cur_info_hash: &mut Option<String>,
        cur_imdb: &mut Option<String>,
        cur_tmdb: &mut Option<u64>,
        cur_tvdb: &mut Option<u64>,
        cur_dl_factor: &mut f64,
        cur_ul_factor: &mut f64,
        cur_cats: &mut Vec<u32>,
        cur_extra: &mut BTreeMap<String, String>,
    ) {
        if local_tag == "enclosure" {
            for attr in e.attributes().flatten() {
                let k = String::from_utf8_lossy(attr.key.as_ref()).to_ascii_lowercase();
                let v = String::from_utf8_lossy(attr.value.as_ref()).to_string();
                if k == "url" && !v.is_empty() {
                    *cur_link = v;
                } else if k == "length" {
                    if let Ok(len) = v.parse::<u64>() {
                        if len > 0 {
                            *cur_size = len;
                        }
                    }
                }
            }
        } else if local_tag == "attr" {
            let mut k_name = String::new();
            let mut k_val = String::new();
            for attr in e.attributes().flatten() {
                let k = String::from_utf8_lossy(attr.key.as_ref()).to_ascii_lowercase();
                let v = String::from_utf8_lossy(attr.value.as_ref()).to_string();
                if k == "name" {
                    k_name = v.to_ascii_lowercase();
                } else if k == "value" {
                    k_val = v;
                }
            }
            match k_name.as_str() {
                "seeders" => *cur_seeders = k_val.parse().ok(),
                "peers" => *cur_peers = k_val.parse().ok(),
                "size" => {
                    if let Ok(sz) = k_val.parse::<u64>() {
                        *cur_size = sz;
                    }
                }
                "infohash" => *cur_info_hash = Some(k_val.to_ascii_lowercase()),
                "imdb" | "imdbid" => {
                    let clean = if k_val.starts_with("tt") {
                        k_val
                    } else {
                        format!("tt{k_val}")
                    };
                    *cur_imdb = Some(clean);
                }
                "tmdbid" | "tmdb" => *cur_tmdb = k_val.parse().ok(),
                "tvdbid" | "tvdb" => *cur_tvdb = k_val.parse().ok(),
                "downloadvolumefactor" => {
                    if let Ok(f) = k_val.parse::<f64>() {
                        *cur_dl_factor = f;
                    }
                }
                "uploadvolumefactor" => {
                    if let Ok(f) = k_val.parse::<f64>() {
                        *cur_ul_factor = f;
                    }
                }
                "category" => {
                    if let Ok(cat) = k_val.parse::<u32>() {
                        cur_cats.push(cat);
                    }
                }
                "" => {}
                other => {
                    cur_extra.insert(other.to_string(), k_val);
                }
            }
        }
    }
}

#[async_trait]
impl IndexerClient for TorznabAdapter {
    fn id(&self) -> &str {
        &self.cfg.id
    }
    fn name(&self) -> &str {
        &self.cfg.name
    }
    fn kind_label(&self) -> &'static str {
        match self.cfg.kind {
            IndexerKind::Newznab => "newznab",
            _ => "torznab",
        }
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
        let body = resp.text().await.map_err(|e| MonarrError::Indexer {
            indexer: self.cfg.id.clone(),
            message: e.to_string(),
        })?;
        let proto = if self.cfg.kind == IndexerKind::Newznab {
            "usenet"
        } else {
            "torrent"
        };
        Self::parse_torznab_xml(&self.cfg.id, &self.cfg.name, proto, &body)
    }

    async fn test_connection(&self) -> Result<String> {
        let mut parsed = url::Url::parse(&self.cfg.url).map_err(|e| MonarrError::Indexer {
            indexer: self.cfg.id.clone(),
            message: e.to_string(),
        })?;
        {
            let mut qp = parsed.query_pairs_mut();
            qp.append_pair("t", "caps");
            if let Some(key) = &self.cfg.api_key {
                qp.append_pair("apikey", key.expose_secret());
            }
        }
        let url = parsed.to_string();
        let resp = self
            .http
            .get(&url)
            .send()
            .await
            .map_err(|e| MonarrError::Indexer {
                indexer: self.cfg.id.clone(),
                message: format!("caps check failed ({}): {e}", redact_url_secrets(&url)),
            })?;
        if !resp.status().is_success() {
            return Err(MonarrError::Indexer {
                indexer: self.cfg.id.clone(),
                message: format!("HTTP {}", resp.status()),
            });
        }
        Ok(format!("caps ok (HTTP {})", resp.status().as_u16()))
    }
}

// ---- UNIT3D Native JSON Adapter ----

pub struct Unit3dAdapter {
    cfg: IndexerConfig,
    http: Client,
}

impl Unit3dAdapter {
    pub fn new(cfg: IndexerConfig, http: Client) -> Self {
        Self { cfg, http }
    }

    pub fn parse_unit3d_json(
        indexer_id: &str,
        indexer_name: &str,
        val: &serde_json::Value,
    ) -> Vec<ReleaseCandidate> {
        let mut out = Vec::new();
        let Some(items) = val.get("data").and_then(|d| d.as_array()) else {
            return out;
        };
        for item in items {
            let attrs = item.get("attributes").unwrap_or(item);
            let title = attrs
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            let download_url = attrs
                .get("download_link")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            if title.is_empty() || download_url.is_empty() {
                continue;
            }
            let size_bytes = attrs.get("size").and_then(|v| v.as_u64()).unwrap_or(0);
            let seeders = attrs
                .get("seeders")
                .and_then(|v| v.as_u64())
                .map(|v| v as u32);
            let leechers = attrs
                .get("leechers")
                .and_then(|v| v.as_u64())
                .map(|v| v as u32);
            let freeleech_str = attrs
                .get("freeleech")
                .and_then(|v| v.as_str())
                .unwrap_or("0%");
            let is_freeleech = freeleech_str == "100%"
                || attrs
                    .get("freeleech")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
            let double_ul = attrs
                .get("double_upload")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let info_hash = attrs
                .get("info_hash")
                .and_then(|v| v.as_str())
                .map(|s| s.to_ascii_lowercase());

            out.push(ReleaseCandidate {
                id: Uuid::new_v4().to_string(),
                indexer_id: indexer_id.to_string(),
                indexer_name: indexer_name.to_string(),
                title,
                download_url,
                info_hash,
                size_bytes,
                seeders,
                leechers,
                is_freeleech,
                download_volume_factor: if is_freeleech { 0.0 } else { 1.0 },
                upload_volume_factor: if double_ul { 2.0 } else { 1.0 },
                published_at: attrs
                    .get("created_at")
                    .and_then(|v| v.as_str())
                    .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                    .map(|d| d.with_timezone(&Utc)),
                categories: Vec::new(),
                imdb_id: attrs
                    .get("imdb_id")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string()),
                tmdb_id: attrs.get("tmdb_id").and_then(|v| v.as_u64()),
                tvdb_id: attrs.get("tvdb_id").and_then(|v| v.as_u64()),
                protocol: "torrent".to_string(),
                extra: BTreeMap::new(),
            });
        }
        out
    }
}

#[async_trait]
impl IndexerClient for Unit3dAdapter {
    fn id(&self) -> &str {
        &self.cfg.id
    }
    fn name(&self) -> &str {
        &self.cfg.name
    }
    fn kind_label(&self) -> &'static str {
        "unit3d"
    }

    async fn search(&self, query: &SearchQuery) -> Result<Vec<ReleaseCandidate>> {
        let base = self.cfg.url.trim_end_matches('/');
        let mut parsed = url::Url::parse(&format!("{base}/api/torrents/filter")).map_err(|e| {
            MonarrError::Indexer {
                indexer: self.cfg.id.clone(),
                message: e.to_string(),
            }
        })?;
        {
            let mut qp = parsed.query_pairs_mut();
            if let Some(q) = &query.text {
                if !q.trim().is_empty() {
                    qp.append_pair("name", q.trim());
                }
            }
            if let Some(imdb) = &query.imdb_id {
                qp.append_pair("imdbId", imdb.trim_start_matches("tt"));
            }
            if let Some(tmdb) = query.tmdb_id {
                qp.append_pair("tmdbId", &tmdb.to_string());
            }
        }
        let mut req = self.http.get(parsed.as_str());
        if let Some(key) = &self.cfg.api_key {
            req = req.bearer_auth(key.expose_secret());
        }
        let resp = req.send().await.map_err(|e| MonarrError::Indexer {
            indexer: self.cfg.id.clone(),
            message: format!(
                "request failed ({}): {e}",
                redact_url_secrets(parsed.as_str())
            ),
        })?;
        if !resp.status().is_success() {
            return Err(MonarrError::Indexer {
                indexer: self.cfg.id.clone(),
                message: format!("HTTP {}", resp.status()),
            });
        }
        let json: serde_json::Value = resp.json().await.map_err(|e| MonarrError::Indexer {
            indexer: self.cfg.id.clone(),
            message: e.to_string(),
        })?;
        Ok(Self::parse_unit3d_json(&self.cfg.id, &self.cfg.name, &json))
    }

    async fn test_connection(&self) -> Result<String> {
        let res = self
            .search(&SearchQuery {
                limit: Some(1),
                ..Default::default()
            })
            .await?;
        Ok(format!("unit3d ok ({} sample results)", res.len()))
    }
}

// ---- Gazelle Native JSON Adapter ----

pub struct GazelleAdapter {
    cfg: IndexerConfig,
    http: Client,
}

impl GazelleAdapter {
    pub fn new(cfg: IndexerConfig, http: Client) -> Self {
        Self { cfg, http }
    }

    pub fn parse_gazelle_json(
        indexer_id: &str,
        indexer_name: &str,
        base_url: &str,
        val: &serde_json::Value,
    ) -> Vec<ReleaseCandidate> {
        let mut out = Vec::new();
        let Some(groups) = val
            .get("response")
            .and_then(|r| r.get("results"))
            .and_then(|r| r.as_array())
        else {
            return out;
        };
        let base = base_url.trim_end_matches('/');
        for g in groups {
            let group_name = g
                .get("groupName")
                .and_then(|v| v.as_str())
                .unwrap_or("Unknown");
            let artist = g.get("artist").and_then(|v| v.as_str()).unwrap_or("");
            let year = g.get("groupYear").and_then(|v| v.as_u64());
            let Some(torrents) = g.get("torrents").and_then(|t| t.as_array()) else {
                continue;
            };
            for t in torrents {
                let tid = t.get("torrentId").and_then(|v| v.as_u64()).unwrap_or(0);
                if tid == 0 {
                    continue;
                }
                let format = t.get("format").and_then(|v| v.as_str()).unwrap_or("");
                let encoding = t.get("encoding").and_then(|v| v.as_str()).unwrap_or("");
                let media = t.get("media").and_then(|v| v.as_str()).unwrap_or("");
                let title = if artist.is_empty() {
                    format!(
                        "{group_name} {} [{media} {format} {encoding}]",
                        year.map(|y| format!("({y})")).unwrap_or_default()
                    )
                } else {
                    format!(
                        "{artist} - {group_name} {} [{media} {format} {encoding}]",
                        year.map(|y| format!("({y})")).unwrap_or_default()
                    )
                };
                let is_freeleech = t
                    .get("isFreeleech")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false)
                    || t.get("isPersonalFreeleech")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                let is_neutral = t
                    .get("isNeutralLeech")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);

                out.push(ReleaseCandidate {
                    id: Uuid::new_v4().to_string(),
                    indexer_id: indexer_id.to_string(),
                    indexer_name: indexer_name.to_string(),
                    title: title.trim().to_string(),
                    download_url: format!("{base}/ajax.php?action=download&id={tid}"),
                    info_hash: None,
                    size_bytes: t.get("size").and_then(|v| v.as_u64()).unwrap_or(0),
                    seeders: t.get("seeders").and_then(|v| v.as_u64()).map(|v| v as u32),
                    leechers: t.get("leechers").and_then(|v| v.as_u64()).map(|v| v as u32),
                    is_freeleech,
                    download_volume_factor: if is_freeleech || is_neutral { 0.0 } else { 1.0 },
                    upload_volume_factor: if is_neutral { 0.0 } else { 1.0 },
                    published_at: None,
                    categories: Vec::new(),
                    imdb_id: None,
                    tmdb_id: None,
                    tvdb_id: None,
                    protocol: "torrent".to_string(),
                    extra: BTreeMap::new(),
                });
            }
        }
        out
    }
}

#[async_trait]
impl IndexerClient for GazelleAdapter {
    fn id(&self) -> &str {
        &self.cfg.id
    }
    fn name(&self) -> &str {
        &self.cfg.name
    }
    fn kind_label(&self) -> &'static str {
        "gazelle"
    }

    async fn search(&self, query: &SearchQuery) -> Result<Vec<ReleaseCandidate>> {
        let base = self.cfg.url.trim_end_matches('/');
        let mut parsed =
            url::Url::parse(&format!("{base}/ajax.php")).map_err(|e| MonarrError::Indexer {
                indexer: self.cfg.id.clone(),
                message: e.to_string(),
            })?;
        {
            let mut qp = parsed.query_pairs_mut();
            qp.append_pair("action", "browse");
            if let Some(q) = &query.text {
                qp.append_pair("searchstr", q.trim());
            }
        }
        let mut req = self.http.get(parsed.as_str());
        if let Some(key) = &self.cfg.api_key {
            req = req.header("Authorization", key.expose_secret());
        }
        if let Some(cookie) = &self.cfg.cookie {
            req = req.header("Cookie", cookie.expose_secret());
        }
        let resp = req.send().await.map_err(|e| MonarrError::Indexer {
            indexer: self.cfg.id.clone(),
            message: format!(
                "request failed ({}): {e}",
                redact_url_secrets(parsed.as_str())
            ),
        })?;
        if !resp.status().is_success() {
            return Err(MonarrError::Indexer {
                indexer: self.cfg.id.clone(),
                message: format!("HTTP {}", resp.status()),
            });
        }
        let json: serde_json::Value = resp.json().await.map_err(|e| MonarrError::Indexer {
            indexer: self.cfg.id.clone(),
            message: e.to_string(),
        })?;
        Ok(Self::parse_gazelle_json(
            &self.cfg.id,
            &self.cfg.name,
            base,
            &json,
        ))
    }

    async fn test_connection(&self) -> Result<String> {
        let base = self.cfg.url.trim_end_matches('/');
        let url = format!("{base}/ajax.php?action=index");
        let mut req = self.http.get(&url);
        if let Some(key) = &self.cfg.api_key {
            req = req.header("Authorization", key.expose_secret());
        }
        if let Some(cookie) = &self.cfg.cookie {
            req = req.header("Cookie", cookie.expose_secret());
        }
        let resp = req.send().await.map_err(|e| MonarrError::Indexer {
            indexer: self.cfg.id.clone(),
            message: e.to_string(),
        })?;
        if !resp.status().is_success() {
            return Err(MonarrError::Indexer {
                indexer: self.cfg.id.clone(),
                message: format!("HTTP {}", resp.status()),
            });
        }
        Ok("gazelle index ok".to_string())
    }
}

// ---- Indexer Hub (Per-Indexer Budget + Circuit Breaker + Fault-Isolated Fan-Out) ----

struct ManagedIndexer {
    cfg: IndexerConfig,
    client: Arc<dyn IndexerClient>,
    bucket: TokenBucket,
    breaker: CircuitBreaker,
}

#[derive(Debug, Clone, Serialize)]
pub struct IndexerStatusView {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub enabled: bool,
    pub priority: i32,
    pub redacted_url: String,
    pub consecutive_failures: u32,
    pub circuit_open_until: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct FanoutSearchReport {
    pub results: Vec<ReleaseCandidate>,
    pub queried_indexers: Vec<String>,
    pub errors: BTreeMap<String, String>,
}

#[derive(Clone)]
pub struct IndexerHub {
    indexers: Arc<Vec<ManagedIndexer>>,
    db: Database,
    events: EventBus,
}

impl IndexerHub {
    pub fn from_configs(configs: &[IndexerConfig], db: Database, events: EventBus) -> Result<Self> {
        let http = Client::builder()
            .timeout(Duration::from_secs(20))
            .user_agent("Monarr/0.1.0")
            .build()
            .map_err(|e| MonarrError::Network(format!("http client build failed: {e}")))?;

        let mut list = Vec::new();
        for cfg in configs {
            let client: Arc<dyn IndexerClient> = match cfg.kind {
                IndexerKind::Torznab | IndexerKind::Newznab => {
                    Arc::new(TorznabAdapter::new(cfg.clone(), http.clone()))
                }
                IndexerKind::Unit3d => Arc::new(Unit3dAdapter::new(cfg.clone(), http.clone())),
                IndexerKind::Gazelle => Arc::new(GazelleAdapter::new(cfg.clone(), http.clone())),
            };
            list.push(ManagedIndexer {
                bucket: TokenBucket::new(cfg.requests_per_minute, cfg.burst),
                breaker: CircuitBreaker::new(3, 30, 3600),
                cfg: cfg.clone(),
                client,
            });
        }
        list.sort_by_key(|m| m.cfg.priority);
        Ok(Self {
            indexers: Arc::new(list),
            db,
            events,
        })
    }

    pub fn list_status(&self) -> Vec<IndexerStatusView> {
        self.indexers
            .iter()
            .map(|m| {
                let (fails, open_until, last_error) = m.breaker.snapshot();
                IndexerStatusView {
                    id: m.cfg.id.clone(),
                    name: m.cfg.name.clone(),
                    kind: m.client.kind_label().to_string(),
                    enabled: m.cfg.enabled,
                    priority: m.cfg.priority,
                    redacted_url: redact_url_secrets(&m.cfg.url),
                    consecutive_failures: fails,
                    circuit_open_until: open_until,
                    last_error,
                }
            })
            .collect()
    }

    pub async fn test_indexer(&self, id: &str) -> Result<String> {
        let target = self
            .indexers
            .iter()
            .find(|m| m.cfg.id == id)
            .ok_or_else(|| MonarrError::NotFound(format!("indexer '{id}' not found")))?;
        let res = target.client.test_connection().await;
        match &res {
            Ok(_) => {
                target.breaker.record_success();
                let _ = self.db.record_indexer_result(id, true, None, None).await;
            }
            Err(e) => {
                let backoff = target.breaker.record_failure(e.to_string());
                let _ = self
                    .db
                    .record_indexer_result(id, false, Some(e.to_string()), backoff)
                    .await;
            }
        }
        res
    }

    /// Fault-isolated concurrent fan-out search across enabled indexers.
    /// Respects per-indexer token buckets and circuit breakers; one failing or
    /// timing-out tracker never blocks healthy trackers from returning results.
    pub async fn search(&self, query: &SearchQuery) -> FanoutSearchReport {
        let mut tasks = Vec::new();
        for m in self.indexers.iter() {
            if !m.cfg.enabled {
                continue;
            }
            if !query.indexer_ids.is_empty() && !query.indexer_ids.iter().any(|id| id == &m.cfg.id)
            {
                continue;
            }
            let id = m.cfg.id.clone();
            let client = Arc::clone(&m.client);
            let bucket = m.bucket.clone();
            let breaker = m.breaker.clone();
            let db = self.db.clone();
            let events = self.events.clone();
            let q = query.clone();

            tasks.push(async move {
                if let Err(until) = breaker.check_ready() {
                    return (
                        id,
                        Err(format!(
                            "circuit open until {}",
                            until.format("%H:%M:%S UTC")
                        )),
                    );
                }
                if let Err(wait) = bucket.try_acquire() {
                    return (
                        id,
                        Err(format!("rate limited (retry in {}ms)", wait.as_millis())),
                    );
                }

                let outcome =
                    tokio::time::timeout(Duration::from_secs(15), client.search(&q)).await;
                match outcome {
                    Ok(Ok(items)) => {
                        breaker.record_success();
                        let _ = db.record_indexer_result(&id, true, None, None).await;
                        (id, Ok(items))
                    }
                    Ok(Err(e)) => {
                        let msg = e.to_string();
                        let backoff = breaker.record_failure(msg.clone());
                        let _ = db
                            .record_indexer_result(&id, false, Some(msg.clone()), backoff)
                            .await;
                        events.publish(MonarrEvent::IndexerHealthChanged {
                            indexer_id: id.clone(),
                            healthy: false,
                            reason: Some(msg.clone()),
                            at: Utc::now(),
                        });
                        (id, Err(msg))
                    }
                    Err(_) => {
                        let msg = "search timed out after 15s".to_string();
                        let backoff = breaker.record_failure(msg.clone());
                        let _ = db
                            .record_indexer_result(&id, false, Some(msg.clone()), backoff)
                            .await;
                        (id, Err(msg))
                    }
                }
            });
        }

        let outcomes = join_all(tasks).await;
        let mut results = Vec::new();
        let mut queried = Vec::new();
        let mut errors = BTreeMap::new();
        let mut seen_hashes = HashSet::new();

        for (id, outcome) in outcomes {
            queried.push(id.clone());
            match outcome {
                Ok(items) => {
                    for item in items {
                        if let Some(ref h) = item.info_hash {
                            if !seen_hashes.insert(format!("{}:{h}", item.indexer_id)) {
                                continue;
                            }
                        }
                        results.push(item);
                    }
                }
                Err(err) => {
                    warn!(indexer = %id, error = %err, "indexer search failed (isolated)");
                    errors.insert(id, err);
                }
            }
        }
        if let Some(limit) = query.limit {
            results.truncate(limit);
        }
        FanoutSearchReport {
            results,
            queried_indexers: queried,
            errors,
        }
    }
}

#[async_trait]
impl Module for IndexerHub {
    fn id(&self) -> ModuleId {
        ModuleId::Indexers
    }

    fn display_name(&self) -> &'static str {
        "Indexer Hub"
    }

    fn description(&self) -> &'static str {
        "Prowlarr-style Torznab/Newznab + native private-tracker API hub with isolated per-indexer rate budgets"
    }

    async fn run(&self, cancel: CancellationToken) -> Result<()> {
        debug!(count = self.indexers.len(), "indexer hub active");
        cancel.cancelled().await;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{http::StatusCode, routing::get, Router};
    use monarr_core::SecretString;
    use tokio::net::TcpListener;

    #[test]
    fn parses_torznab_xml_with_freeleech_and_ids() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
        <rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
          <channel>
            <item>
              <title>Dune.Part.Two.2024.2160p.UHD.BluRay.REMUX.DV.TrueHD.Atmos-Group</title>
              <enclosure url="https://tracker.test/dl/123" length="75161927680" type="application/x-bittorrent" />
              <torznab:attr name="seeders" value="42" />
              <torznab:attr name="peers" value="50" />
              <torznab:attr name="infohash" value="ABCDEF0123456789ABCDEF0123456789ABCDEF01" />
              <torznab:attr name="imdb" value="15239678" />
              <torznab:attr name="downloadvolumefactor" value="0" />
              <torznab:attr name="uploadvolumefactor" value="1" />
              <torznab:attr name="category" value="2045" />
            </item>
          </channel>
        </rss>"#;

        let items = TorznabAdapter::parse_torznab_xml("ptp", "PTP", "torrent", xml).unwrap();
        assert_eq!(items.len(), 1);
        let item = &items[0];
        assert!(item.is_freeleech);
        assert_eq!(item.seeders, Some(42));
        assert_eq!(item.leechers, Some(8));
        assert_eq!(item.imdb_id.as_deref(), Some("tt15239678"));
        assert_eq!(item.size_bytes, 75_161_927_680);
    }

    #[tokio::test]
    async fn fanout_search_isolates_failing_indexer_from_healthy_indexer() {
        let app = Router::new()
            .route(
                "/good",
                get(|| async {
                    r#"<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
                      <channel><item>
                        <title>Test.Show.S01E01.1080p.WEB-DL-GRP</title>
                        <link>https://good.test/dl/1</link>
                        <torznab:attr name="seeders" value="10" />
                      </item></channel></rss>"#
                }),
            )
            .route("/bad", get(|| async { StatusCode::INTERNAL_SERVER_ERROR }));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let cfgs = vec![
            IndexerConfig {
                id: "bad-tracker".into(),
                name: "Bad Tracker".into(),
                kind: IndexerKind::Torznab,
                url: format!("http://{addr}/bad"),
                api_key: Some(SecretString::new("secret123")),
                cookie: None,
                enabled: true,
                requests_per_minute: 60,
                burst: 5,
                priority: 1,
                categories: vec![],
                rss_interval_secs: None,
            },
            IndexerConfig {
                id: "good-tracker".into(),
                name: "Good Tracker".into(),
                kind: IndexerKind::Torznab,
                url: format!("http://{addr}/good"),
                api_key: Some(SecretString::new("secret456")),
                cookie: None,
                enabled: true,
                requests_per_minute: 60,
                burst: 5,
                priority: 2,
                categories: vec![],
                rss_interval_secs: None,
            },
        ];

        let db = Database::open_in_memory().unwrap();
        let hub = IndexerHub::from_configs(&cfgs, db, EventBus::default()).unwrap();
        let report = hub
            .search(&SearchQuery {
                text: Some("Test Show".into()),
                ..Default::default()
            })
            .await;

        assert_eq!(report.results.len(), 1);
        assert_eq!(report.results[0].indexer_id, "good-tracker");
        assert!(report.errors.contains_key("bad-tracker"));
        // Verify API key was redacted in error message.
        assert!(!report.errors["bad-tracker"].contains("secret123"));
    }
}
