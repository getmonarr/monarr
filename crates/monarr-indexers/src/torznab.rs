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
    redact_embedded_urls, ExternalIdScheme, IndexerSearchIntent, MediaKind, MonarrError,
    ReleaseCandidate, Result, SearchQuery, SecretString,
};
use monarr_kernel::LruCache;
use quick_xml::events::{BytesDecl, BytesEnd, BytesStart, BytesText, Event};
use quick_xml::Writer;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::Cursor;
use std::sync::{Arc, Mutex};
use uuid::Uuid;

pub const MAX_TORZNAB_TOKENS: usize = 4_096;
pub const TORZNAB_TOKEN_TTL_MINS: i64 = 15;
pub const MAX_TORZNAB_ITEMS: usize = 250;
pub const MAX_TORZNAB_XML_BYTES: usize = 2 * 1024 * 1024;
const RSS_CACHE_FRESH_SECS: i64 = 60;

#[derive(Clone)]
pub struct TorznabTokenEntry {
    pub indexer_id: String,
    pub download_url: SecretString,
    pub title: String,
    pub protocol: String,
    pub expires_at: DateTime<Utc>,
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
        let token = Uuid::new_v4().simple().to_string();
        let entry = TorznabTokenEntry {
            indexer_id: indexer_id.to_string(),
            download_url: SecretString::new(download_url),
            title: title.to_string(),
            protocol: protocol.to_string(),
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
    elem.push_attribute(("description", safe_desc.as_str()));
    let _ = writer.write_event(Event::Empty(elem));
    String::from_utf8(writer.into_inner().into_inner()).unwrap_or_default()
}

fn write_text_elem(writer: &mut Writer<Cursor<Vec<u8>>>, tag: &str, text: &str) -> Result<()> {
    writer
        .write_event(Event::Start(BytesStart::new(tag)))
        .map_err(|e| MonarrError::Internal(format!("xml start {tag}: {e}")))?;
    writer
        .write_event(Event::Text(BytesText::new(text)))
        .map_err(|e| MonarrError::Internal(format!("xml text {tag}: {e}")))?;
    writer
        .write_event(Event::End(BytesEnd::new(tag)))
        .map_err(|e| MonarrError::Internal(format!("xml end {tag}: {e}")))?;
    Ok(())
}

fn write_torznab_attr(writer: &mut Writer<Cursor<Vec<u8>>>, name: &str, value: &str) -> Result<()> {
    let mut elem = BytesStart::new("torznab:attr");
    elem.push_attribute(("name", name));
    elem.push_attribute(("value", value));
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

    let mut tv_params = vec!["q", "season", "ep"];
    let mut movie_params = vec!["q"];
    if supported_id_schemes.contains(&ExternalIdScheme::Tvdb) || supported_id_schemes.is_empty() {
        tv_params.push("tvdbid");
    }
    if supported_id_schemes.contains(&ExternalIdScheme::Imdb) || supported_id_schemes.is_empty() {
        tv_params.push("imdbid");
        movie_params.push("imdbid");
    }
    if supported_id_schemes.contains(&ExternalIdScheme::Tmdb) || supported_id_schemes.is_empty() {
        tv_params.push("tmdbid");
        movie_params.push("tmdbid");
    }
    if supported_id_schemes.contains(&ExternalIdScheme::TvMaze) {
        tv_params.push("rid");
    }

    writer
        .write_event(Event::Start(BytesStart::new("searching")))
        .map_err(|e| MonarrError::Internal(e.to_string()))?;

    for (tag, avail, params) in [
        ("search", "yes", "q".to_string()),
        ("tv-search", "yes", tv_params.join(",")),
        ("movie-search", "yes", movie_params.join(",")),
        ("music-search", "yes", "q".to_string()),
        ("book-search", "yes", "q".to_string()),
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

    let all_cats = standard_newznab_categories();
    for &(parent_id, parent_name) in all_cats.iter().filter(|(id, _)| id % 1000 == 0) {
        let include_parent = configured_categories.is_empty()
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
            let include_sub = configured_categories.is_empty()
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

/// Serialize `ReleaseCandidate` items into Torznab RSS 2.0 XML with opaque proxy download tokens.
pub fn render_search_rss_xml(
    channel_title: &str,
    candidates: &[ReleaseCandidate],
    tokens: &TorznabDownloadTokenCache,
    download_prefix: &str,
    apikey_param: Option<&str>,
    seed_goals_by_indexer: &HashMap<String, IndexerSeedGoals>,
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

    let prefix = download_prefix.trim_end_matches('/');
    for cand in candidates.iter().take(MAX_TORZNAB_ITEMS) {
        if writer.get_ref().get_ref().len() > MAX_TORZNAB_XML_BYTES {
            break;
        }
        let token = tokens.issue(
            &cand.indexer_id,
            &cand.download_url,
            &cand.title,
            &cand.protocol,
        );
        let dl_url = match apikey_param.map(str::trim).filter(|s| !s.is_empty()) {
            Some(key) => format!(
                "{prefix}/torznab/{}/download?token={token}&apikey={key}",
                cand.indexer_id
            ),
            None => format!(
                "{prefix}/torznab/{}/download?token={token}",
                cand.indexer_id
            ),
        };
        let mime = if cand.protocol.eq_ignore_ascii_case("usenet") {
            "application/x-nzb"
        } else {
            "application/x-bittorrent"
        };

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
            .write_event(Event::Text(BytesText::new(&guid_val)))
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

fn parse_categories_param(raw: Option<&str>) -> Vec<u32> {
    raw.unwrap_or_default()
        .split(',')
        .filter_map(|s| s.trim().parse::<u32>().ok())
        .collect()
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
        let Some(func) = req.t.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
            return TorznabProxyResponse::error(400, 200, "Missing required parameter 't'", None);
        };
        let func_l = func.to_ascii_lowercase();
        let is_all = indexer_id.eq_ignore_ascii_case("all");

        // Verify indexer existence and collect capabilities/seed goals.
        let (target_name, schemes, cats, seed_goals): (
            String,
            Vec<ExternalIdScheme>,
            Vec<u32>,
            HashMap<String, IndexerSeedGoals>,
        ) = {
            let guard = self.hub.indexers.read().await;
            let mut goals = HashMap::new();
            if is_all {
                let mut all_schemes = Vec::new();
                let mut all_cats = Vec::new();
                for m in guard.iter().filter(|m| m.cfg.enabled && m.searchable) {
                    for s in &m.capabilities.supported_id_schemes {
                        if !all_schemes.contains(s) {
                            all_schemes.push(s.clone());
                        }
                    }
                    for &c in &m.cfg.categories {
                        if !all_cats.contains(&c) {
                            all_cats.push(c);
                        }
                    }
                    goals.insert(
                        m.cfg.id.clone(),
                        IndexerSeedGoals {
                            seed_ratio: m.cfg.seed_ratio,
                            seed_time_mins: m.cfg.seed_time_mins,
                        },
                    );
                }
                (
                    "Monarr All Indexers".to_string(),
                    all_schemes,
                    all_cats,
                    goals,
                )
            } else {
                let Some(m) = guard.iter().find(|m| m.cfg.id == indexer_id) else {
                    return TorznabProxyResponse::error(
                        404,
                        203,
                        &format!("Unknown indexer '{indexer_id}'"),
                        None,
                    );
                };
                goals.insert(
                    m.cfg.id.clone(),
                    IndexerSeedGoals {
                        seed_ratio: m.cfg.seed_ratio,
                        seed_time_mins: m.cfg.seed_time_mins,
                    },
                );
                (
                    m.cfg.name.clone(),
                    m.capabilities.supported_id_schemes.clone(),
                    m.cfg.categories.clone(),
                    goals,
                )
            }
        };

        // Enrich seed goals from native_indexers 0029 columns if present.
        let mut seed_goals = seed_goals;
        if let Ok(native_map) = crate::telemetry::list_native_indexer_telemetry(&self.hub.db).await
        {
            for (id, nt) in native_map {
                let entry = seed_goals.entry(id).or_default();
                if entry.seed_ratio.is_none() {
                    entry.seed_ratio = nt.seed_ratio;
                }
                if entry.seed_time_mins.is_none() {
                    entry.seed_time_mins = nt.seed_time_mins;
                }
            }
        }

        if func_l == "caps" {
            return match render_caps_xml(&target_name, &schemes, &cats) {
                Ok(xml) => TorznabProxyResponse::ok_xml(xml),
                Err(e) => TorznabProxyResponse::error(500, 500, &e.to_string(), None),
            };
        }

        let media_kind = match func_l.as_str() {
            "search" => None,
            "tvsearch" => Some(MediaKind::Tv),
            "movie" => Some(MediaKind::Movie),
            "music" => Some(MediaKind::Music),
            "book" => Some(MediaKind::Book),
            _ => {
                return TorznabProxyResponse::error(
                    400,
                    202,
                    &format!("Unsupported Torznab function '{func}'"),
                    None,
                );
            }
        };

        let req_cats = parse_categories_param(req.cat.as_deref());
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

        // Use rid (TVRage ID) as fallback text only if no other ID/text is set.
        let text_q = req
            .q
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .or_else(|| {
                if req.tvdbid.is_none()
                    && req.tmdbid.is_none()
                    && imdb_norm.is_none()
                    && req.rid.is_some()
                {
                    req.rid.map(|r| r.to_string())
                } else {
                    None
                }
            });

        let is_rss_poll = text_q.is_none()
            && imdb_norm.is_none()
            && req.tmdbid.is_none()
            && req.tvdbid.is_none()
            && req.season.is_none()
            && req.ep.is_none();

        let query = SearchQuery {
            text: text_q,
            kind: media_kind,
            imdb_id: imdb_norm,
            tmdb_id: req.tmdbid,
            tvdb_id: req.tvdbid,
            season: req.season,
            episode: req.ep,
            categories: req_cats,
            indexer_ids: if is_all {
                Vec::new()
            } else {
                vec![indexer_id.to_string()]
            },
            limit: Some(limit.saturating_add(offset).min(MAX_TORZNAB_ITEMS)),
            year: req.year,
            air_date: None,
            absolute_episode: None,
            season_pack: None,
        };

        // Serve fresh RSS polls directly from RssRingCache if polled within 60s.
        let mut results = if is_rss_poll {
            let since = Utc::now() - ChronoDuration::seconds(RSS_CACHE_FRESH_SECS);
            let cached = self
                .hub
                .recent_rss_items(if is_all { None } else { Some(indexer_id) }, since)
                .await;
            if !cached.is_empty() {
                cached
            } else {
                let report = self
                    .hub
                    .search_with_intent(&query, IndexerSearchIntent::RssSync)
                    .await;
                if let Some(resp) = Self::check_fanout_errors(is_all, indexer_id, &report) {
                    return resp;
                }
                report.results
            }
        } else {
            let report = self
                .hub
                .search_with_intent(&query, IndexerSearchIntent::Interactive)
                .await;
            if let Some(resp) = Self::check_fanout_errors(is_all, indexer_id, &report) {
                return resp;
            }
            report.results
        };

        // Apply category filter if needed and slice by offset/limit.
        if !query.categories.is_empty() {
            results.retain(|c| {
                c.categories.is_empty()
                    || c.categories.iter().any(|cc| {
                        query
                            .categories
                            .iter()
                            .any(|qc| *qc == *cc || (*qc % 1000 == 0 && *cc / 1000 == *qc / 1000))
                    })
            });
        }
        let sliced: Vec<ReleaseCandidate> = results.into_iter().skip(offset).take(limit).collect();

        match render_search_rss_xml(
            &target_name,
            &sliced,
            &self.hub.torznab_tokens,
            download_prefix,
            apikey_for_links,
            &seed_goals,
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
        if is_all || !report.results.is_empty() {
            return None;
        }
        let err = report.errors.get(indexer_id)?;
        let low = err.to_ascii_lowercase();
        if low.contains("hourly quota exhausted")
            || low.contains("rate limited")
            || low.contains("circuit open")
        {
            Some(TorznabProxyResponse::error(429, 429, err, Some(60)))
        } else {
            Some(TorznabProxyResponse::error(502, 500, err, None))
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
        self.hub
            .download_release_payload(TorrentDownloadRequest {
                indexer_id: Some(&entry.indexer_id),
                url: entry.download_url.expose_secret(),
                max_bytes: DEFAULT_MAX_TORRENT_BYTES,
                intent: IndexerSearchIntent::Interactive,
                extra_headers: &[],
                timeout_override: None,
            })
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
