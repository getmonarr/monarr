//! `MonarrSwarm` catalog indexer adapter, `SwarmCatalogProvider` trait, and Torznab helpers.
//!
//! Security & privacy invariants:
//! - Emits opaque `monarr-swarm+https://swarm.local/manifests/<raw_info_sha256>` URLs ONLY.
//! - Zero tracker passkeys, apikeys, cookies, or external URLs ever appear in XML or links.
//! - `soft_quarantined` and `tombstoned` releases are strictly hidden from automated grabs.
//! - When no [`SwarmCatalogProvider`] is attached, [`DisabledSwarmCatalogProvider`] fails closed.

use async_trait::async_trait;
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use monarr_core::{
    strip_invalid_xml_chars, IndexerClient, MonarrError, ReleaseCandidate, Result, SearchQuery,
};
use monarr_kernel::LruCache;
use quick_xml::events::{BytesDecl, BytesEnd, BytesStart, BytesText, Event};
use quick_xml::Writer;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::Cursor;
use std::sync::{Arc, Mutex};
use uuid::Uuid;

/// Canonical manifest URI scheme emitted by [`SwarmIndexer`].
pub const SWARM_MANIFEST_SCHEME: &str = "monarr-swarm+https://";
/// Bounded capacity for opaque swarm Torznab download tokens.
pub const MAX_SWARM_TORZNAB_TOKENS: usize = 4_096;
/// TTL for opaque swarm Torznab download tokens (`15 minutes`).
pub const SWARM_TORZNAB_TOKEN_TTL_MINS: i64 = 15;
/// Maximum items serialized into swarm Torznab XML feeds.
pub const MAX_SWARM_TORZNAB_ITEMS: usize = 250;

/// Health snapshot reported by a [`SwarmCatalogProvider`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwarmCatalogStatus {
    pub enabled: bool,
    pub log_seq: u64,
    pub last_synced_at: Option<String>,
    pub detail: String,
}

/// Normalized local catalog entry exposed to `monarr-indexers`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SwarmCatalogEntry {
    pub info_hash_v1: String,
    pub info_hash_v2: Option<String>,
    pub raw_info_sha256: String,
    pub title: String,
    pub size_bytes: u64,
    pub seeders: Option<u32>,
    pub leechers: Option<u32>,
    pub is_freeleech: bool,
    pub bounty_multiplier: f64,
    pub published_at: Option<DateTime<Utc>>,
    pub categories: Vec<u32>,
    pub imdb_id: Option<String>,
    pub tmdb_id: Option<u64>,
    pub tvdb_id: Option<u64>,
    /// `"active"`, `"soft_quarantined"`, or `"tombstoned"`.
    pub quarantined_state: String,
    pub uploader_id: Option<String>,
}

/// Trait implemented by `monarr-swarm` (or test fixtures) to back [`SwarmIndexer`].
#[async_trait]
pub trait SwarmCatalogProvider: Send + Sync {
    async fn search(&self, query: &SearchQuery) -> Result<Vec<SwarmCatalogEntry>>;
    async fn fetch_torrent(&self, raw_info_sha256: &str) -> Result<Vec<u8>>;
    fn status(&self) -> SwarmCatalogStatus {
        SwarmCatalogStatus {
            enabled: true,
            log_seq: 0,
            last_synced_at: None,
            detail: "ok".to_string(),
        }
    }
}

/// Fail-closed default provider used when `ModuleId::Swarm` is disabled or unattached.
#[derive(Debug, Default)]
pub struct DisabledSwarmCatalogProvider;

#[async_trait]
impl SwarmCatalogProvider for DisabledSwarmCatalogProvider {
    async fn search(&self, _query: &SearchQuery) -> Result<Vec<SwarmCatalogEntry>> {
        Err(MonarrError::ModuleUnavailable(
            "Monarr Mycelium swarm catalog is disabled".into(),
        ))
    }

    async fn fetch_torrent(&self, _raw_info_sha256: &str) -> Result<Vec<u8>> {
        Err(MonarrError::ModuleUnavailable(
            "Monarr Mycelium swarm catalog is disabled".into(),
        ))
    }

    fn status(&self) -> SwarmCatalogStatus {
        SwarmCatalogStatus {
            enabled: false,
            log_seq: 0,
            last_synced_at: None,
            detail: "disabled".to_string(),
        }
    }
}

/// Native `IndexerClient` adapter backed strictly by local `swarm_catalog.db`.
pub struct SwarmIndexer {
    id: String,
    name: String,
    provider: Arc<dyn SwarmCatalogProvider>,
}

impl SwarmIndexer {
    pub fn new(
        id: impl Into<String>,
        name: impl Into<String>,
        provider: Arc<dyn SwarmCatalogProvider>,
    ) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            provider,
        }
    }

    pub fn disabled(id: impl Into<String>, name: impl Into<String>) -> Self {
        Self::new(id, name, Arc::new(DisabledSwarmCatalogProvider))
    }

    pub fn provider(&self) -> &Arc<dyn SwarmCatalogProvider> {
        &self.provider
    }

    fn entry_to_candidate(&self, entry: SwarmCatalogEntry) -> Option<ReleaseCandidate> {
        // Defense-in-depth: never expose quarantined or tombstoned releases to automated grabs.
        if entry.quarantined_state != "active" {
            return None;
        }
        let sha_clean = entry.raw_info_sha256.trim().to_ascii_lowercase();
        if sha_clean.len() != 64
            || !sha_clean
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return None;
        }
        let manifest_url = format!("{SWARM_MANIFEST_SCHEME}swarm.local/manifests/{sha_clean}");
        let mut extra = BTreeMap::new();
        extra.insert("raw_info_sha256".to_string(), sha_clean.clone());
        extra.insert("swarm_manifest".to_string(), "true".to_string());
        extra.insert("quarantined_state".to_string(), "active".to_string());
        if let Some(ref v2) = entry.info_hash_v2 {
            extra.insert("info_hash_v2".to_string(), v2.to_ascii_lowercase());
        }
        if let Some(ref up) = entry.uploader_id {
            extra.insert("uploader_id".to_string(), up.clone());
        }
        let upload_factor = if entry.bounty_multiplier.is_finite() && entry.bounty_multiplier > 0.0
        {
            entry.bounty_multiplier
        } else {
            1.0
        };
        Some(ReleaseCandidate {
            id: sha_clean,
            indexer_id: self.id.clone(),
            indexer_name: self.name.clone(),
            title: entry.title,
            download_url: manifest_url,
            info_hash: Some(entry.info_hash_v1.to_ascii_lowercase()),
            size_bytes: entry.size_bytes,
            seeders: entry.seeders,
            leechers: entry.leechers,
            is_freeleech: entry.is_freeleech,
            download_volume_factor: if entry.is_freeleech { 0.0 } else { 1.0 },
            upload_volume_factor: upload_factor,
            published_at: entry.published_at,
            categories: entry.categories,
            imdb_id: entry.imdb_id,
            tmdb_id: entry.tmdb_id,
            tvdb_id: entry.tvdb_id,
            protocol: "torrent".to_string(),
            extra,
        })
    }
}

#[async_trait]
impl IndexerClient for SwarmIndexer {
    fn id(&self) -> &str {
        &self.id
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn kind_label(&self) -> &'static str {
        "monarr_swarm"
    }

    async fn search(&self, query: &SearchQuery) -> Result<Vec<ReleaseCandidate>> {
        let entries = self.provider.search(query).await?;
        let mut out = Vec::with_capacity(entries.len());
        for entry in entries {
            if let Some(cand) = self.entry_to_candidate(entry) {
                out.push(cand);
            }
        }
        Ok(out)
    }

    async fn test_connection(&self) -> Result<String> {
        let st = self.provider.status();
        if !st.enabled {
            return Err(MonarrError::ModuleUnavailable(
                "Monarr Mycelium swarm catalog is disabled".into(),
            ));
        }
        Ok(format!("ok (log_seq={}, detail={})", st.log_seq, st.detail))
    }
}

/// Bounded 4,096-entry, 15-minute TTL cache mapping opaque hex tokens to `raw_info_sha256`.
#[derive(Clone, Default)]
pub struct SwarmTorznabTokenCache {
    inner: Arc<Mutex<SwarmTokenMap>>,
}

struct SwarmTokenMap(LruCache<String, (String, DateTime<Utc>)>);

impl Default for SwarmTokenMap {
    fn default() -> Self {
        Self(LruCache::new(MAX_SWARM_TORZNAB_TOKENS))
    }
}

impl SwarmTorznabTokenCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn issue(&self, raw_info_sha256: &str) -> String {
        let token = Uuid::new_v4().simple().to_string();
        let exp = Utc::now() + ChronoDuration::minutes(SWARM_TORZNAB_TOKEN_TTL_MINS);
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.0.insert(token.clone(), (raw_info_sha256.to_ascii_lowercase(), exp));
        token
    }

    pub fn resolve(&self, token: &str) -> Option<String> {
        let key = token.trim().to_string();
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let (sha, exp) = g.0.get(&key)?.clone();
        if Utc::now() >= exp {
            g.0.remove(&key);
            return None;
        }
        Some(sha)
    }
}

/// Render Torznab `<caps>` XML for the local `MonarrSwarm` catalog.
pub fn render_swarm_caps_xml(server_title: &str) -> Result<String> {
    let mut writer = Writer::new(Cursor::new(Vec::with_capacity(1024)));
    writer
        .write_event(Event::Decl(BytesDecl::new("1.0", Some("UTF-8"), None)))
        .map_err(|e| MonarrError::Internal(e.to_string()))?;
    writer
        .write_event(Event::Start(BytesStart::new("caps")))
        .map_err(|e| MonarrError::Internal(e.to_string()))?;
    let mut srv = BytesStart::new("server");
    srv.push_attribute(("title", strip_invalid_xml_chars(server_title).as_ref()));
    writer
        .write_event(Event::Empty(srv))
        .map_err(|e| MonarrError::Internal(e.to_string()))?;
    let mut limits = BytesStart::new("limits");
    limits.push_attribute(("max", "250"));
    limits.push_attribute(("default", "100"));
    writer
        .write_event(Event::Empty(limits))
        .map_err(|e| MonarrError::Internal(e.to_string()))?;
    writer
        .write_event(Event::Start(BytesStart::new("searching")))
        .map_err(|e| MonarrError::Internal(e.to_string()))?;
    for (tag, params) in [
        ("search", "q"),
        ("tv-search", "q,tvdbid,imdbid,tmdbid,season,ep"),
        ("movie-search", "q,imdbid,tmdbid"),
        ("music-search", "q"),
        ("book-search", "q"),
    ] {
        let mut s = BytesStart::new(tag);
        s.push_attribute(("available", "yes"));
        s.push_attribute(("supportedParams", params));
        writer
            .write_event(Event::Empty(s))
            .map_err(|e| MonarrError::Internal(e.to_string()))?;
    }
    writer
        .write_event(Event::End(BytesEnd::new("searching")))
        .map_err(|e| MonarrError::Internal(e.to_string()))?;
    writer
        .write_event(Event::End(BytesEnd::new("caps")))
        .map_err(|e| MonarrError::Internal(e.to_string()))?;
    Ok(String::from_utf8(writer.into_inner().into_inner()).unwrap_or_default())
}

/// Render Torznab RSS 2.0 XML with opaque `/torznab/swarm/download/{token}` links (zero passkeys).
pub fn render_swarm_rss_xml(
    channel_title: &str,
    candidates: &[ReleaseCandidate],
    tokens: &SwarmTorznabTokenCache,
    download_prefix: &str,
) -> Result<String> {
    let mut writer = Writer::new(Cursor::new(Vec::with_capacity(4096)));
    writer
        .write_event(Event::Decl(BytesDecl::new("1.0", Some("UTF-8"), None)))
        .map_err(|e| MonarrError::Internal(e.to_string()))?;
    let mut rss = BytesStart::new("rss");
    rss.push_attribute(("version", "2.0"));
    rss.push_attribute(("xmlns:torznab", "http://torznab.com/schemas/2015/feed"));
    writer
        .write_event(Event::Start(rss))
        .map_err(|e| MonarrError::Internal(e.to_string()))?;
    writer
        .write_event(Event::Start(BytesStart::new("channel")))
        .map_err(|e| MonarrError::Internal(e.to_string()))?;
    write_xml_text(&mut writer, "title", channel_title)?;
    let prefix = download_prefix.trim_end_matches('/');

    for cand in candidates.iter().take(MAX_SWARM_TORZNAB_ITEMS) {
        if cand
            .extra
            .get("quarantined_state")
            .is_some_and(|s| s != "active")
        {
            continue;
        }
        let Some(raw_sha) = cand.extra.get("raw_info_sha256") else {
            continue;
        };
        let tok = tokens.issue(raw_sha);
        let dl_url = format!("{prefix}/torznab/swarm/download/{tok}");
        writer
            .write_event(Event::Start(BytesStart::new("item")))
            .map_err(|e| MonarrError::Internal(e.to_string()))?;
        write_xml_text(&mut writer, "title", &cand.title)?;
        write_xml_text(&mut writer, "guid", raw_sha)?;
        write_xml_text(&mut writer, "link", &dl_url)?;
        let size_s = cand.size_bytes.to_string();
        write_xml_text(&mut writer, "size", &size_s)?;
        let mut enc = BytesStart::new("enclosure");
        enc.push_attribute(("url", dl_url.as_str()));
        enc.push_attribute(("length", size_s.as_str()));
        enc.push_attribute(("type", "application/x-bittorrent"));
        writer
            .write_event(Event::Empty(enc))
            .map_err(|e| MonarrError::Internal(e.to_string()))?;
        if let Some(ref ih) = cand.info_hash {
            write_tz_attr(&mut writer, "infohash", ih)?;
        }
        if let Some(seeders) = cand.seeders {
            write_tz_attr(&mut writer, "seeders", &seeders.to_string())?;
        }
        if let Some(leechers) = cand.leechers {
            write_tz_attr(&mut writer, "peers", &leechers.to_string())?;
        }
        write_tz_attr(
            &mut writer,
            "downloadvolumefactor",
            if cand.is_freeleech { "0" } else { "1" },
        )?;
        write_tz_attr(
            &mut writer,
            "uploadvolumefactor",
            &cand.upload_volume_factor.to_string(),
        )?;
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

fn write_xml_text(writer: &mut Writer<Cursor<Vec<u8>>>, tag: &str, text: &str) -> Result<()> {
    writer
        .write_event(Event::Start(BytesStart::new(tag)))
        .map_err(|e| MonarrError::Internal(e.to_string()))?;
    writer
        .write_event(Event::Text(BytesText::new(&strip_invalid_xml_chars(text))))
        .map_err(|e| MonarrError::Internal(e.to_string()))?;
    writer
        .write_event(Event::End(BytesEnd::new(tag)))
        .map_err(|e| MonarrError::Internal(e.to_string()))?;
    Ok(())
}

fn write_tz_attr(writer: &mut Writer<Cursor<Vec<u8>>>, name: &str, value: &str) -> Result<()> {
    let mut elem = BytesStart::new("torznab:attr");
    elem.push_attribute(("name", name));
    elem.push_attribute(("value", strip_invalid_xml_chars(value).as_ref()));
    writer
        .write_event(Event::Empty(elem))
        .map_err(|e| MonarrError::Internal(e.to_string()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockCatalog(Vec<SwarmCatalogEntry>);

    #[async_trait]
    impl SwarmCatalogProvider for MockCatalog {
        async fn search(&self, _query: &SearchQuery) -> Result<Vec<SwarmCatalogEntry>> {
            Ok(self.0.clone())
        }

        async fn fetch_torrent(&self, _raw_info_sha256: &str) -> Result<Vec<u8>> {
            Ok(b"d4:infod1:ai1eee".to_vec())
        }
    }

    #[tokio::test]
    async fn swarm_indexer_filters_quarantined_and_emits_zero_passkey_xml() {
        let active_sha = "a".repeat(64);
        let quar_sha = "b".repeat(64);
        let tomb_sha = "c".repeat(64);
        let idx = SwarmIndexer::new(
            "swarm",
            "Monarr Mycelium",
            Arc::new(MockCatalog(vec![
                SwarmCatalogEntry {
                    info_hash_v1: "1".repeat(40),
                    info_hash_v2: Some(active_sha.clone()),
                    raw_info_sha256: active_sha.clone(),
                    title: "Clean.2026.2160p.DV-MYC".into(),
                    size_bytes: 1_000_000,
                    seeders: Some(5),
                    leechers: Some(1),
                    is_freeleech: true,
                    bounty_multiplier: 2.0,
                    published_at: Some(Utc::now()),
                    categories: vec![2040],
                    imdb_id: Some("tt1234567".into()),
                    tmdb_id: Some(123),
                    tvdb_id: None,
                    quarantined_state: "active".into(),
                    uploader_id: Some("m-1".into()),
                },
                SwarmCatalogEntry {
                    info_hash_v1: "2".repeat(40),
                    info_hash_v2: None,
                    raw_info_sha256: quar_sha,
                    title: "Quarantined.2026".into(),
                    size_bytes: 500,
                    seeders: Some(1),
                    leechers: Some(0),
                    is_freeleech: false,
                    bounty_multiplier: 1.0,
                    published_at: None,
                    categories: vec![2040],
                    imdb_id: None,
                    tmdb_id: None,
                    tvdb_id: None,
                    quarantined_state: "soft_quarantined".into(),
                    uploader_id: None,
                },
                SwarmCatalogEntry {
                    info_hash_v1: "3".repeat(40),
                    info_hash_v2: None,
                    raw_info_sha256: tomb_sha,
                    title: "Tombstoned.2026".into(),
                    size_bytes: 500,
                    seeders: Some(0),
                    leechers: Some(0),
                    is_freeleech: false,
                    bounty_multiplier: 1.0,
                    published_at: None,
                    categories: vec![2040],
                    imdb_id: None,
                    tmdb_id: None,
                    tvdb_id: None,
                    quarantined_state: "tombstoned".into(),
                    uploader_id: None,
                },
            ])),
        );

        let hits = idx.search(&SearchQuery::default()).await.unwrap();
        assert_eq!(hits.len(), 1);
        assert!(hits[0]
            .download_url
            .starts_with("monarr-swarm+https://swarm.local/manifests/"));
        assert!(!hits[0].download_url.contains("passkey"));

        let tokens = SwarmTorznabTokenCache::new();
        let xml =
            render_swarm_rss_xml("Mycelium", &hits, &tokens, "http://127.0.0.1:7878").unwrap();
        assert!(xml.contains("Clean.2026.2160p.DV-MYC"));
        assert!(xml.contains("/torznab/swarm/download/"));
        assert!(!xml.contains("Quarantined"));
        assert!(!xml.contains("Tombstoned"));
        assert!(!xml.contains("passkey"));
        assert!(!xml.contains("apikey"));

        let tok = xml
            .split_once("/torznab/swarm/download/")
            .unwrap()
            .1
            .split(['<', '"'])
            .next()
            .unwrap();
        assert_eq!(tokens.resolve(tok).as_deref(), Some(active_sha.as_str()));
        assert!(render_swarm_caps_xml("Mycelium")
            .unwrap()
            .contains("tv-search"));

        // Disabled provider fails closed.
        let disabled = SwarmIndexer::disabled("swarm", "Mycelium");
        assert!(disabled.search(&SearchQuery::default()).await.is_err());
        assert!(disabled.test_connection().await.is_err());
    }
}
