#![cfg_attr(not(feature = "bt-external"), allow(dead_code))]

use chrono::{Datelike, Duration as ChronoDuration, Utc};
use flate2::read::GzDecoder;
use monarr_core::{
    ClientVersionInfo, GeoPrecision, GeoResolver, GlobeAtlasStatus, GlobeBackendSummary,
    GlobeHomeAnchor, GlobePeerState, GlobePeerView, GlobePulse, GlobePulseKind, GlobeSnapshot,
    GlobeStats, GlobeTorrentSummary, MmdbReader, MonarrConfig, MonarrError, Result,
    TorrentPeerBatch, TransferBackendKind,
};
use monarr_db::{Database, GlobeFlowDeltaRow};
use ring::hmac;
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{BufReader, BufWriter, Read, Write};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use tokio::sync::RwLock;
use tracing::{info, warn};

const MAX_TOKEN_CACHE: usize = 8192;
const MAX_HISTORY_COUNTERS: usize = 16_384;
const MAX_ATLAS_GZ_BYTES: usize = 160 * 1024 * 1024;
const MAX_ATLAS_RAW_BYTES: usize = 320 * 1024 * 1024;
const MAX_ASN_GZ_BYTES: usize = 64 * 1024 * 1024;
const MAX_ASN_RAW_BYTES: usize = 128 * 1024 * 1024;
const DBIP_ATTRIBUTION: &str = "IP Geolocation by DB-IP (https://db-ip.com, CC BY 4.0)";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PersistedHomeAnchor {
    pub lat: f64,
    pub lon: f64,
    pub label: String,
}

#[derive(Debug, Default)]
struct TokenRegistry {
    map: HashMap<String, String>,
    order: VecDeque<String>,
}

impl TokenRegistry {
    fn insert(&mut self, token: String, endpoint: String) {
        if let Some(existing) = self.map.get_mut(&token) {
            *existing = endpoint;
            return;
        }
        while self.map.len() >= MAX_TOKEN_CACHE {
            if let Some(old) = self.order.pop_front() {
                self.map.remove(&old);
            } else {
                break;
            }
        }
        self.order.push_back(token.clone());
        self.map.insert(token, endpoint);
    }

    fn get(&self, token: &str) -> Option<String> {
        self.map.get(token).cloned()
    }
}

#[derive(Debug, Clone, Default)]
struct PrevCounter {
    downloaded: u64,
    uploaded: u64,
    have_rx_count: u64,
}

/// Last transfer totals read for each peer. A reading only covers the busiest
/// torrents of the clients that answered, so totals outlive the readings that
/// miss them. Otherwise a returning peer would be counted from zero again.
#[derive(Debug, Default)]
struct HistoryCounters {
    /// Keyed by client and torrent, then peer.
    peers: HashMap<(String, String), (PrevCounter, u64)>,
    clients: HashSet<String>,
    tick: u64,
}

impl HistoryCounters {
    fn drop_oldest(&mut self, max: usize) {
        let excess = self.peers.len().saturating_sub(max);
        if excess == 0 {
            return;
        }
        let mut seen: Vec<u64> = self.peers.values().map(|(_, tick)| *tick).collect();
        let (_, newest_dropped, _) = seen.select_nth_unstable(excess - 1);
        let newest_dropped = *newest_dropped;
        // The latest reading stays whole, even if it exceeds the limit alone.
        let latest = self.tick;
        self.peers
            .retain(|_, (_, tick)| *tick > newest_dropped || *tick == latest);
    }
}

pub struct GlobeService {
    pub resolver: Arc<GeoResolver>,
    token_key: hmac::Key,
    tokens: Mutex<TokenRegistry>,
    prev_live: Mutex<HashMap<(String, String), PrevCounter>>,
    prev_history: Mutex<HistoryCounters>,
    atlas_download_lock: tokio::sync::Mutex<()>,
    auto_home: Mutex<Option<GlobeHomeAnchor>>,
    last_wan_probe: Mutex<Option<Instant>>,
    wan_detect_in_flight: AtomicBool,
}

pub fn parse_backend_filter(raw: Option<&str>) -> Option<TransferBackendKind> {
    let s = raw?.trim().to_ascii_lowercase();
    let head = s.split(':').next().unwrap_or(s.as_str());
    match head {
        "" | "all" => None,
        "qbittorrent" | "qbit" => Some(TransferBackendKind::Qbittorrent),
        "transmission" => Some(TransferBackendKind::Transmission),
        "usenet" | "sabnzbd" | "nzbget" => Some(TransferBackendKind::Usenet),
        _ => None,
    }
}

pub fn parse_instance_filter(raw: Option<&str>) -> Option<String> {
    let s = raw?.trim();
    if s.is_empty() || s.eq_ignore_ascii_case("all") {
        return None;
    }
    if let Some((_, inst)) = s.split_once(':') {
        let trimmed = inst.trim();
        return (!trimmed.is_empty()).then(|| trimmed.to_string());
    }
    let low = s.to_ascii_lowercase();
    if matches!(
        low.as_str(),
        "qbittorrent" | "qbit" | "transmission" | "usenet" | "sabnzbd" | "nzbget"
    ) {
        None
    } else {
        Some(s.to_string())
    }
}

pub fn backend_key(kind: TransferBackendKind) -> &'static str {
    match kind {
        TransferBackendKind::Qbittorrent => "qbittorrent",
        TransferBackendKind::Transmission => "transmission",
        TransferBackendKind::Usenet => "usenet",
        TransferBackendKind::MonarrSwarm => "monarr_swarm",
    }
}

fn backend_display_label(kind: TransferBackendKind) -> &'static str {
    match kind {
        TransferBackendKind::Qbittorrent => "qBittorrent",
        TransferBackendKind::Transmission => "Transmission",
        TransferBackendKind::Usenet => "Usenet",
        TransferBackendKind::MonarrSwarm => "MonarrSwarm",
    }
}

fn instance_display_label(
    cfg: &MonarrConfig,
    kind: TransferBackendKind,
    instance_id: &str,
    multi_qbit: bool,
) -> String {
    if kind == TransferBackendKind::Qbittorrent {
        let norm = instance_id.trim();
        if !norm.is_empty() {
            if let Some(qcfg) = cfg
                .clients
                .all_qbittorrent_configs()
                .into_iter()
                .find(|q| q.effective_instance_id().eq_ignore_ascii_case(norm))
            {
                let dn = qcfg.effective_display_name();
                if multi_qbit || !norm.eq_ignore_ascii_case("primary") {
                    return dn;
                }
            } else if multi_qbit || !norm.eq_ignore_ascii_case("primary") {
                return format!("qBittorrent · {norm}");
            }
        }
    }
    backend_display_label(kind).to_string()
}

impl GlobeService {
    pub fn init(cfg: &MonarrConfig) -> Arc<Self> {
        let resolver = Arc::new(GeoResolver::new());
        let city_candidates: Vec<PathBuf> = [
            cfg.globe.geoip_city_mmdb.clone(),
            Some(
                cfg.general
                    .data_dir
                    .join("geoip")
                    .join("dbip-city-lite.mmdb"),
            ),
        ]
        .into_iter()
        .flatten()
        .collect();

        for path in city_candidates {
            if path.is_file() {
                match resolver.reload_city_from_path(&path) {
                    Ok(()) => {
                        info!(path = %path.display(), "loaded offline GeoIP city database");
                        break;
                    }
                    Err(e) => {
                        warn!(path = %path.display(), error = %e, "failed loading GeoIP city database");
                    }
                }
            }
        }

        let asn_candidates: Vec<PathBuf> = [
            cfg.globe.geoip_asn_mmdb.clone(),
            Some(
                cfg.general
                    .data_dir
                    .join("geoip")
                    .join("dbip-asn-lite.mmdb"),
            ),
        ]
        .into_iter()
        .flatten()
        .collect();

        for asn_path in asn_candidates {
            if asn_path.is_file() {
                match resolver.reload_asn_from_path(&asn_path) {
                    Ok(()) => {
                        info!(path = %asn_path.display(), "loaded offline GeoIP ASN database");
                        break;
                    }
                    Err(e) => {
                        warn!(path = %asn_path.display(), error = %e, "failed loading GeoIP ASN database");
                    }
                }
            }
        }

        let mut key_bytes = [0u8; 32];
        let rng = SystemRandom::new();
        rng.fill(&mut key_bytes)
            .expect("CSPRNG failed initializing globe token key");
        let token_key = hmac::Key::new(hmac::HMAC_SHA256, &key_bytes);

        Arc::new(Self {
            resolver,
            token_key,
            tokens: Mutex::new(TokenRegistry::default()),
            prev_live: Mutex::new(HashMap::new()),
            prev_history: Mutex::new(HistoryCounters::default()),
            atlas_download_lock: tokio::sync::Mutex::new(()),
            auto_home: Mutex::new(None),
            last_wan_probe: Mutex::new(None),
            wan_detect_in_flight: AtomicBool::new(false),
        })
    }

    pub fn home_anchor(&self, cfg: &MonarrConfig) -> GlobeHomeAnchor {
        match (cfg.globe.home_lat, cfg.globe.home_lon) {
            (Some(lat), Some(lon))
                if lat.is_finite()
                    && lon.is_finite()
                    && (-90.0..=90.0).contains(&lat)
                    && (-180.0..=180.0).contains(&lon) =>
            {
                GlobeHomeAnchor {
                    lat,
                    lon,
                    label: cfg.globe.home_label.clone(),
                    configured: true,
                }
            }
            _ => {
                if cfg.globe.auto_detect_wan_home {
                    if let Some(auto) = self.auto_home.lock().ok().and_then(|g| g.clone()) {
                        return auto;
                    }
                }
                GlobeHomeAnchor {
                    // Static fallback unless `auto_detect_wan_home = true` or user sets a custom pin
                    lat: 40.71,
                    lon: -74.01,
                    label: cfg.globe.home_label.clone(),
                    configured: false,
                }
            }
        }
    }

    pub fn has_auto_home(&self) -> bool {
        self.auto_home
            .lock()
            .ok()
            .map(|g| g.is_some())
            .unwrap_or(false)
    }

    pub async fn detect_wan_home(&self, enabled: bool, force: bool) -> Option<GlobeHomeAnchor> {
        if !enabled {
            return None;
        }
        if self
            .wan_detect_in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return if force {
                None
            } else {
                self.auto_home.lock().ok().and_then(|g| g.clone())
            };
        }
        struct InFlightGuard<'a>(&'a AtomicBool);
        impl Drop for InFlightGuard<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        let _in_flight = InFlightGuard(&self.wan_detect_in_flight);

        if !force {
            if let Some(existing) = self.auto_home.lock().ok().and_then(|g| g.clone()) {
                return Some(existing);
            }
            if let Ok(mut guard) = self.last_wan_probe.lock() {
                if let Some(prev) = *guard {
                    if prev.elapsed() < Duration::from_secs(300) {
                        return None;
                    }
                }
                *guard = Some(Instant::now());
            }
        } else if let Ok(mut guard) = self.last_wan_probe.lock() {
            *guard = Some(Instant::now());
        }

        let anchor = self.lookup_wan_home().await?;
        if let Ok(mut guard) = self.auto_home.lock() {
            *guard = Some(anchor.clone());
        }
        Some(anchor)
    }

    /// A user-requested preview must not change the active anchor or opt in to
    /// future background lookups. Only detect_wan_home updates the auto cache.
    pub async fn lookup_wan_home(&self) -> Option<GlobeHomeAnchor> {
        let http = monarr_kernel::HttpClientPool::try_shared()
            .ok()?
            .no_redirect_ssrf();

        // Prefer local offline City MMDB when loaded so no geo coordinates are queried externally.
        if self.resolver.info().city_loaded {
            if let Some(ip) = fetch_public_wan_ip(http).await {
                let loc = self.resolver.resolve(ip, None);
                if loc.precision == GeoPrecision::City
                    && (loc.lat.abs() > 0.01 || loc.lon.abs() > 0.01)
                {
                    let anchor = GlobeHomeAnchor {
                        lat: ((loc.lat as f64) * 100.0).round() / 100.0,
                        lon: ((loc.lon as f64) * 100.0).round() / 100.0,
                        label: loc.area_label,
                        configured: true,
                    };
                    return Some(anchor);
                }
            }
        }

        // One-shot HTTPS city lookup when City MMDB is not yet installed or lacked a city record.
        for url in ["https://ipwho.is/", "https://get.geojs.io/v1/ip/geo.json"] {
            let Ok(resp) = http.get(url).send().await else {
                continue;
            };
            if !resp.status().is_success() {
                continue;
            }
            let Ok(val) = resp.json::<serde_json::Value>().await else {
                continue;
            };
            if let Some(anchor) = parse_wan_geo_json(&val) {
                return Some(anchor);
            }
        }

        warn!("unable to auto-resolve WAN home anchor; keeping fallback");
        None
    }

    pub fn atlas_status(&self) -> GlobeAtlasStatus {
        let info = self.resolver.info();
        GlobeAtlasStatus {
            city_loaded: info.city_loaded,
            city_path: info.city_path,
            city_db_type: info.city_db_type,
            city_build_epoch: info.city_build_epoch,
            asn_loaded: info.asn_loaded,
            asn_path: info.asn_path,
            attribution: if info.city_loaded || info.asn_loaded {
                DBIP_ATTRIBUTION.to_string()
            } else {
                "Built-in ISO-2 Country Centroid Fallback (no City MMDB loaded)".to_string()
            },
            fallback_mode: if info.city_loaded {
                "city".to_string()
            } else {
                "country_centroid".to_string()
            },
        }
    }

    fn derive_peer_token(&self, ip: IpAddr, port: u16) -> String {
        let endpoint = format!("{ip}:{port}");
        let tag = hmac::sign(&self.token_key, endpoint.as_bytes());
        let hex_full = hex::encode(tag.as_ref());
        let token = format!("p_{}", &hex_full[..12]);
        if let Ok(mut reg) = self.tokens.lock() {
            reg.insert(token.clone(), endpoint);
        }
        token
    }

    pub fn resolve_token_endpoint(&self, token: &str) -> Option<String> {
        self.tokens.lock().ok().and_then(|g| g.get(token))
    }

    pub fn build_snapshot(
        &self,
        cfg: &MonarrConfig,
        batches: &[TorrentPeerBatch],
        clients: &[ClientVersionInfo],
        info_hash_filter: Option<&str>,
        backend_filter: Option<TransferBackendKind>,
        instance_filter: Option<&str>,
    ) -> GlobeSnapshot {
        let filter_norm = info_hash_filter
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty());
        let instance_norm = instance_filter
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty());

        let qbit_client_count = clients
            .iter()
            .filter(|c| c.backend == TransferBackendKind::Qbittorrent)
            .count();
        let multi_qbit = qbit_client_count > 1 || cfg.clients.all_qbittorrent_configs().len() > 1;

        let max_peers = cfg.globe.max_peers_per_frame.clamp(50, 2000);
        let mut stats = GlobeStats::default();
        let mut torrents = Vec::new();
        let mut peers_out = Vec::new();
        let mut pulses = Vec::new();

        let mut backends_out: Vec<GlobeBackendSummary> = Vec::new();
        let mut backend_idx: HashMap<(String, String), usize> = HashMap::new();
        for c in clients {
            if c.backend == TransferBackendKind::MonarrSwarm {
                continue;
            }
            let inst_raw = c.instance_id.trim();
            let inst_key = inst_raw.to_ascii_lowercase();
            let k = (backend_key(c.backend).to_string(), inst_key);
            if let Some(&idx) = backend_idx.get(&k) {
                backends_out[idx].reachable |= c.reachable;
                backends_out[idx].read_only &= c.read_only;
            } else {
                backend_idx.insert(k, backends_out.len());
                backends_out.push(GlobeBackendSummary {
                    backend: c.backend,
                    instance_id: (!inst_raw.is_empty()).then(|| inst_raw.to_string()),
                    label: instance_display_label(cfg, c.backend, inst_raw, multi_qbit),
                    reachable: c.reachable,
                    read_only: c.read_only,
                    active_torrents: 0,
                    total_peers: 0,
                    mapped_peers: 0,
                    dl_bps: 0,
                    ul_bps: 0,
                });
            }
        }

        let mut next_live_counters: HashMap<(String, String), PrevCounter> = HashMap::new();
        let prev_live = self.prev_live.lock().map(|g| g.clone()).unwrap_or_default();

        for batch in batches {
            if batch.backend == TransferBackendKind::MonarrSwarm {
                stats.private_swarm_peers =
                    stats.private_swarm_peers.saturating_add(batch.peers.len());
                continue;
            }
            let inst_raw = batch.instance_id.trim();
            let bk_key = (
                backend_key(batch.backend).to_string(),
                inst_raw.to_ascii_lowercase(),
            );
            let b_idx = if let Some(&idx) = backend_idx.get(&bk_key) {
                idx
            } else {
                let idx = backends_out.len();
                backend_idx.insert(bk_key, idx);
                backends_out.push(GlobeBackendSummary {
                    backend: batch.backend,
                    instance_id: (!inst_raw.is_empty()).then(|| inst_raw.to_string()),
                    label: instance_display_label(cfg, batch.backend, inst_raw, multi_qbit),
                    reachable: true,
                    read_only: false,
                    active_torrents: 0,
                    total_peers: 0,
                    mapped_peers: 0,
                    dl_bps: 0,
                    ul_bps: 0,
                });
                idx
            };

            let hash_low = batch.info_hash.to_ascii_lowercase();
            let mut batch_dl = 0u64;
            let mut batch_ul = 0u64;
            let mut batch_mapped = 0usize;
            for p in &batch.peers {
                batch_dl = batch_dl.saturating_add(p.download_rate_bps);
                batch_ul = batch_ul.saturating_add(p.upload_rate_bps);
                if let Ok(ip) = p.ip.trim().parse::<IpAddr>() {
                    let loc = self.resolver.resolve(ip, p.country.as_deref());
                    if matches!(
                        loc.precision,
                        GeoPrecision::City | GeoPrecision::CountryCentroid
                    ) {
                        batch_mapped += 1;
                    }
                }
            }
            {
                let bsum = &mut backends_out[b_idx];
                bsum.active_torrents += 1;
                bsum.total_peers = bsum.total_peers.saturating_add(batch.peers.len());
                bsum.mapped_peers = bsum.mapped_peers.saturating_add(batch_mapped);
                bsum.dl_bps = bsum.dl_bps.saturating_add(batch_dl);
                bsum.ul_bps = bsum.ul_bps.saturating_add(batch_ul);
            }

            if let Some(bf) = backend_filter {
                if batch.backend != bf {
                    continue;
                }
            }
            if let Some(ref inst_f) = instance_norm {
                if !batch.instance_id.trim().eq_ignore_ascii_case(inst_f) {
                    continue;
                }
            }

            torrents.push(GlobeTorrentSummary {
                info_hash: hash_low.clone(),
                name: batch.name.clone(),
                backend: batch.backend,
                peer_count: batch.peers.len(),
                dl_bps: batch_dl,
                ul_bps: batch_ul,
            });

            if let Some(ref f) = filter_norm {
                if &hash_low != f {
                    continue;
                }
            }

            stats.active_torrents += 1;
            stats.candidate_peers = stats.candidate_peers.saturating_add(batch.candidate_peers);

            for p in &batch.peers {
                stats.total_peers += 1;
                stats.total_dl_bps = stats.total_dl_bps.saturating_add(p.download_rate_bps);
                stats.total_ul_bps = stats.total_ul_bps.saturating_add(p.upload_rate_bps);

                let Ok(ip) = p.ip.trim().parse::<IpAddr>() else {
                    stats.unmapped_peers += 1;
                    continue;
                };
                let loc = self.resolver.resolve(ip, p.country.as_deref());
                match loc.precision {
                    GeoPrecision::Private => {
                        stats.private_peers += 1;
                        continue;
                    }
                    GeoPrecision::Unknown => {
                        stats.unmapped_peers += 1;
                        continue;
                    }
                    GeoPrecision::City | GeoPrecision::CountryCentroid => {}
                }
                stats.mapped_peers += 1;

                let peer_token = self.derive_peer_token(ip, p.port);
                let state = classify_peer_state(p.download_rate_bps, p.upload_rate_bps, &p.flags);
                match state {
                    GlobePeerState::FeedingUs => stats.feeding_us_peers += 1,
                    GlobePeerState::WeFeed => stats.we_feed_peers += 1,
                    GlobePeerState::Bidirectional => stats.bidirectional_peers += 1,
                    GlobePeerState::Choked | GlobePeerState::Snubbed => {}
                }

                let counter_key = (hash_low.clone(), peer_token.clone());
                let prev = prev_live.get(&counter_key);
                if let Some(prev_c) = prev {
                    if p.have_rx_count > prev_c.have_rx_count && pulses.len() < 120 {
                        pulses.push(GlobePulse {
                            kind: GlobePulseKind::Have,
                            peer_token: peer_token.clone(),
                            torrent_hash: hash_low.clone(),
                            lat: loc.lat,
                            lon: loc.lon,
                            area_label: loc.area_label.clone(),
                        });
                    }
                } else if pulses.len() < 80 {
                    pulses.push(GlobePulse {
                        kind: GlobePulseKind::Connected,
                        peer_token: peer_token.clone(),
                        torrent_hash: hash_low.clone(),
                        lat: loc.lat,
                        lon: loc.lon,
                        area_label: loc.area_label.clone(),
                    });
                }

                next_live_counters.insert(
                    counter_key,
                    PrevCounter {
                        downloaded: p.downloaded_bytes,
                        uploaded: p.uploaded_bytes,
                        have_rx_count: p.have_rx_count,
                    },
                );

                let network_label = match (&loc.asn, &loc.asn_org) {
                    (Some(n), Some(org)) if !org.trim().is_empty() => {
                        Some(format!("AS{n} · {}", org.trim()))
                    }
                    (_, Some(org)) if !org.trim().is_empty() => Some(org.trim().to_string()),
                    (Some(n), None) => Some(format!("AS{n}")),
                    _ => None,
                };

                peers_out.push(GlobePeerView {
                    peer_token,
                    torrent_hash: hash_low.clone(),
                    torrent_name: batch.name.clone(),
                    backend: batch.backend,
                    area_label: loc.area_label,
                    country_code: loc.country_code,
                    geo_key: loc.geo_key,
                    lat: loc.lat,
                    lon: loc.lon,
                    precision: loc.precision,
                    network_label,
                    client: p.client.clone(),
                    progress: p.progress,
                    dl_bps: p.download_rate_bps,
                    ul_bps: p.upload_rate_bps,
                    downloaded_bytes: p.downloaded_bytes,
                    uploaded_bytes: p.uploaded_bytes,
                    flags: p.flags.clone(),
                    rtt_ms: p.rtt_ms,
                    is_inbound: p.is_inbound,
                    have_rx_count: p.have_rx_count,
                    state,
                });
            }
        }

        if let Ok(mut g) = self.prev_live.lock() {
            *g = next_live_counters;
        }

        peers_out.sort_by(|a, b| {
            let ra = a.dl_bps.saturating_add(a.ul_bps);
            let rb = b.dl_bps.saturating_add(b.ul_bps);
            rb.cmp(&ra)
                .then_with(|| b.downloaded_bytes.cmp(&a.downloaded_bytes))
                .then_with(|| a.peer_token.cmp(&b.peer_token))
        });
        peers_out.truncate(max_peers);

        torrents.sort_by(|a, b| {
            let ra = a.dl_bps.saturating_add(a.ul_bps);
            let rb = b.dl_bps.saturating_add(b.ul_bps);
            rb.cmp(&ra).then_with(|| b.peer_count.cmp(&a.peer_count))
        });

        GlobeSnapshot {
            captured_at: Utc::now(),
            home: self.home_anchor(cfg),
            atlas: self.atlas_status(),
            stats,
            active_backend: backend_filter.filter(|b| *b != TransferBackendKind::MonarrSwarm),
            backends: backends_out,
            torrents,
            peers: peers_out,
            pulses,
        }
    }

    fn collect_history_tick_rows(&self, batches: &[TorrentPeerBatch]) -> Vec<GlobeFlowDeltaRow> {
        let now = Utc::now();
        let mut agg: HashMap<(String, String), GlobeFlowDeltaRow> = HashMap::new();
        let mut guard = self.prev_history.lock().unwrap_or_else(|e| e.into_inner());
        let history = &mut *guard;
        history.tick += 1;
        let mut answered = HashSet::new();

        for batch in batches {
            if batch.backend == TransferBackendKind::MonarrSwarm {
                continue;
            }
            let hash_low = batch.info_hash.to_ascii_lowercase();
            let client = format!(
                "{}:{}",
                backend_key(batch.backend),
                batch.instance_id.trim().to_ascii_lowercase()
            );
            let owner = format!("{client}:{hash_low}");
            // Totals run since each peer connected. In a client's first reading they
            // include traffic from before Monarr started, which may be recorded already.
            let baseline_only = !history.clients.contains(&client);
            answered.insert(client);
            for p in &batch.peers {
                let Ok(ip) = p.ip.trim().parse::<IpAddr>() else {
                    continue;
                };
                let loc = self.resolver.resolve(ip, p.country.as_deref());
                if !matches!(
                    loc.precision,
                    GeoPrecision::City | GeoPrecision::CountryCentroid
                ) {
                    continue;
                }
                let token = self.derive_peer_token(ip, p.port);
                let ckey = (owner.clone(), token);
                let current = PrevCounter {
                    downloaded: p.downloaded_bytes,
                    uploaded: p.uploaded_bytes,
                    have_rx_count: p.have_rx_count,
                };
                let prev = match history.peers.get(&ckey) {
                    Some((prev, _)) => prev.clone(),
                    None if baseline_only => current.clone(),
                    None => PrevCounter::default(),
                };

                // Guard against reconnect counter resets.
                let delta_in = if p.downloaded_bytes >= prev.downloaded {
                    p.downloaded_bytes - prev.downloaded
                } else {
                    p.downloaded_bytes
                };
                let delta_out = if p.uploaded_bytes >= prev.uploaded {
                    p.uploaded_bytes - prev.uploaded
                } else {
                    p.uploaded_bytes
                };
                let delta_have = p.have_rx_count.saturating_sub(prev.have_rx_count);

                history.peers.insert(ckey, (current, history.tick));

                if delta_in == 0
                    && delta_out == 0
                    && delta_have == 0
                    && p.download_rate_bps == 0
                    && p.upload_rate_bps == 0
                {
                    continue;
                }

                let key = (hash_low.clone(), loc.geo_key.clone());
                let entry = agg.entry(key).or_insert_with(|| GlobeFlowDeltaRow {
                    observed_at: now,
                    info_hash: hash_low.clone(),
                    backend: backend_key(batch.backend).to_string(),
                    geo_key: loc.geo_key.clone(),
                    area_label: loc.area_label.clone(),
                    country_code: loc.country_code.clone(),
                    lat: loc.lat,
                    lon: loc.lon,
                    bytes_in: 0,
                    bytes_out: 0,
                    peak_dl_bps: 0,
                    peak_ul_bps: 0,
                    peer_samples: 0,
                    have_pulses: 0,
                });
                entry.bytes_in = entry.bytes_in.saturating_add(delta_in);
                entry.bytes_out = entry.bytes_out.saturating_add(delta_out);
                entry.peak_dl_bps = entry.peak_dl_bps.max(p.download_rate_bps);
                entry.peak_ul_bps = entry.peak_ul_bps.max(p.upload_rate_bps);
                entry.peer_samples = entry.peer_samples.saturating_add(1);
                entry.have_pulses = entry.have_pulses.saturating_add(delta_have);
            }
        }

        history.clients.extend(answered);
        history.drop_oldest(MAX_HISTORY_COUNTERS);

        agg.into_values().collect()
    }

    /// Traffic that passes while recording is off must not appear once it is on again.
    pub fn forget_history_totals(&self) {
        *self.prev_history.lock().unwrap_or_else(|e| e.into_inner()) = HistoryCounters::default();
    }

    pub fn flush_history_tick_to_telemetry(
        &self,
        batches: &[TorrentPeerBatch],
        telemetry_db: &monarr_db::TelemetryDb,
    ) -> usize {
        let rows = self.collect_history_tick_rows(batches);
        let count = rows.len();
        telemetry_db.enqueue_globe_deltas(rows);
        count
    }

    pub async fn download_free_atlas(
        &self,
        kind: &str,
        cfg_lock: &Arc<RwLock<MonarrConfig>>,
        db: &Database,
    ) -> Result<GlobeAtlasStatus> {
        let norm = kind.trim().to_ascii_lowercase();
        let (want_city, want_asn) = match norm.as_str() {
            "" | "city" => (true, false),
            "asn" => (false, true),
            "both" | "all" => (true, true),
            other => {
                return Err(MonarrError::Parse(format!(
                    "unsupported atlas kind '{other}' (expected 'city', 'asn', or 'both')"
                )));
            }
        };

        let _dl_guard = self.atlas_download_lock.try_lock().map_err(|_| {
            MonarrError::Network("atlas download already in progress; please wait".into())
        })?;

        let data_dir = cfg_lock.read().await.general.data_dir.clone();
        let geoip_dir = data_dir.join("geoip");
        std::fs::create_dir_all(&geoip_dir)?;

        if want_city {
            let (target_path, reader) = Self::download_single_dbip_mmdb(
                "dbip-city-lite",
                "dbip-city-lite.mmdb",
                MAX_ATLAS_GZ_BYTES,
                MAX_ATLAS_RAW_BYTES,
                &geoip_dir,
            )
            .await?;

            self.resolver
                .reload_city_from_reader(reader, Some(target_path.display().to_string()));

            let path_str = target_path.display().to_string();
            db.set_kv(
                "globe:city_mmdb_path",
                &serde_json::Value::String(path_str.clone()),
            )
            .await?;
            let is_auto_home = {
                let mut cfg = cfg_lock.write().await;
                cfg.globe.geoip_city_mmdb = Some(target_path);
                cfg.globe.auto_detect_wan_home
                    && (cfg.globe.home_lat.is_none() || cfg.globe.home_lon.is_none())
            };
            if is_auto_home {
                let _ = self.detect_wan_home(true, true).await;
            }
            info!(path = %path_str, "installed and activated DB-IP Lite City MMDB atlas");
        }

        if want_asn {
            let (target_path, reader) = Self::download_single_dbip_mmdb(
                "dbip-asn-lite",
                "dbip-asn-lite.mmdb",
                MAX_ASN_GZ_BYTES,
                MAX_ASN_RAW_BYTES,
                &geoip_dir,
            )
            .await?;

            self.resolver
                .reload_asn_from_reader(reader, Some(target_path.display().to_string()));

            let path_str = target_path.display().to_string();
            db.set_kv(
                "globe:asn_mmdb_path",
                &serde_json::Value::String(path_str.clone()),
            )
            .await?;
            {
                let mut cfg = cfg_lock.write().await;
                cfg.globe.geoip_asn_mmdb = Some(target_path);
            }
            info!(path = %path_str, "installed and activated DB-IP Lite ASN MMDB atlas");
        }

        Ok(self.atlas_status())
    }

    async fn download_single_dbip_mmdb(
        prefix: &str,
        filename: &str,
        max_gz_bytes: usize,
        max_raw_bytes: usize,
        geoip_dir: &Path,
    ) -> Result<(PathBuf, MmdbReader)> {
        let http_pool = monarr_kernel::HttpClientPool::try_shared()?;

        let now = Utc::now();
        let prev_month = now - ChronoDuration::days(now.day() as i64 + 1);
        let candidates = [
            format!(
                "https://download.db-ip.com/free/{prefix}-{:04}-{:02}.mmdb.gz",
                now.year(),
                now.month()
            ),
            format!(
                "https://download.db-ip.com/free/{prefix}-{:04}-{:02}.mmdb.gz",
                prev_month.year(),
                prev_month.month()
            ),
        ];

        let gz_tmp_path = geoip_dir.join(format!("{filename}.gz.part"));
        let tmp_path = geoip_dir.join(format!("{filename}.tmp"));
        let target_path = geoip_dir.join(filename);
        let _ = std::fs::remove_file(&gz_tmp_path);
        let _ = std::fs::remove_file(&tmp_path);

        let mut downloaded_gz = false;
        let mut last_err = String::new();
        for url in &candidates {
            match monarr_kernel::send_with_ssrf_redirects_with_policy(
                http_pool,
                reqwest::Method::GET,
                url,
                monarr_kernel::IpScopePolicy::PublicOnly,
                true,
                3,
                |req, _| req.timeout(std::time::Duration::from_secs(300)),
            )
            .await
            {
                Ok(mut resp) if resp.status().is_success() => {
                    if let Some(len) = resp.content_length() {
                        if len as usize > max_gz_bytes {
                            return Err(MonarrError::Network(format!(
                                "{prefix} download exceeds {} MB safety limit",
                                max_gz_bytes / (1024 * 1024)
                            )));
                        }
                    }
                    let file = tokio::fs::File::create(&gz_tmp_path).await.map_err(|e| {
                        MonarrError::Internal(format!("failed creating atlas temp file: {e}"))
                    })?;
                    let mut writer = tokio::io::BufWriter::with_capacity(64 * 1024, file);
                    let mut total_written: usize = 0;
                    while let Some(chunk) = resp.chunk().await.map_err(|e| {
                        let _ = std::fs::remove_file(&gz_tmp_path);
                        MonarrError::Network(format!("atlas download failed: {e}"))
                    })? {
                        total_written = total_written.saturating_add(chunk.len());
                        if total_written > max_gz_bytes {
                            drop(writer);
                            let _ = std::fs::remove_file(&gz_tmp_path);
                            return Err(MonarrError::Network(
                                "atlas compressed payload exceeded safety limit".into(),
                            ));
                        }
                        if let Err(e) = writer.write_all(&chunk).await {
                            drop(writer);
                            let _ = std::fs::remove_file(&gz_tmp_path);
                            return Err(MonarrError::Internal(format!(
                                "failed writing atlas download: {e}"
                            )));
                        }
                    }
                    if let Err(e) = writer.flush().await {
                        let _ = std::fs::remove_file(&gz_tmp_path);
                        return Err(MonarrError::Internal(format!(
                            "failed flushing atlas download: {e}"
                        )));
                    }
                    downloaded_gz = true;
                    break;
                }
                Ok(resp) => {
                    let _ = std::fs::remove_file(&gz_tmp_path);
                    last_err = format!("{url} -> HTTP {}", resp.status());
                }
                Err(e) => {
                    let _ = std::fs::remove_file(&gz_tmp_path);
                    last_err = format!("{url} -> {e}");
                }
            }
        }

        if !downloaded_gz {
            let _ = std::fs::remove_file(&gz_tmp_path);
            return Err(MonarrError::Network(format!(
                "failed downloading DB-IP Lite {prefix}: {last_err}"
            )));
        }

        let gz_src = gz_tmp_path.clone();
        let raw_dst = tmp_path.clone();
        tokio::task::spawn_blocking(move || {
            decompress_gz_file_bounded(&gz_src, &raw_dst, max_raw_bytes)
        })
        .await
        .map_err(|e| {
            let _ = std::fs::remove_file(&gz_tmp_path);
            let _ = std::fs::remove_file(&tmp_path);
            MonarrError::Internal(format!("decompression task failed: {e}"))
        })??;

        // Validate MMDB header & tree structure via file-backed pread without loading into RAM.
        if let Err(e) = MmdbReader::from_file(&tmp_path) {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(e);
        }

        if let Err(e) = std::fs::rename(&tmp_path, &target_path) {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(e.into());
        }

        let reader = MmdbReader::from_file(&target_path)?;
        Ok((target_path, reader))
    }

    pub async fn geocode_location(&self, query: &str) -> Result<Vec<serde_json::Value>> {
        let q: String = query.trim().chars().take(120).collect();
        if q.chars().count() < 2 {
            return Ok(Vec::new());
        }

        let http = monarr_kernel::HttpClientPool::try_shared()?.no_redirect_ssrf();

        let resp = http
            .get("https://nominatim.openstreetmap.org/search")
            .header(
                reqwest::header::USER_AGENT,
                "Monarr/0.1.0 (https://getmonarr.com)",
            )
            .timeout(std::time::Duration::from_secs(8))
            .query(&[
                ("format", "jsonv2"),
                ("limit", "6"),
                ("addressdetails", "1"),
                ("q", q.as_str()),
            ])
            .send()
            .await
            .map_err(|e| MonarrError::Network(format!("geocode lookup failed: {e}")))?;

        if !resp.status().is_success() {
            return Err(MonarrError::Network(format!(
                "geocode lookup HTTP {}",
                resp.status()
            )));
        }

        let items: Vec<serde_json::Value> = resp
            .json()
            .await
            .map_err(|e| MonarrError::Parse(format!("invalid geocode response: {e}")))?;

        let mut out = Vec::with_capacity(items.len());
        for item in items {
            let Some(lat) = item.get("lat").and_then(|v| {
                v.as_str()
                    .and_then(|s| s.parse::<f64>().ok())
                    .or_else(|| v.as_f64())
            }) else {
                continue;
            };
            let Some(lon) = item.get("lon").and_then(|v| {
                v.as_str()
                    .and_then(|s| s.parse::<f64>().ok())
                    .or_else(|| v.as_f64())
            }) else {
                continue;
            };
            if !lat.is_finite() || !lon.is_finite() {
                continue;
            }
            let fuzzy_lat = (lat * 100.0).round() / 100.0;
            let fuzzy_lon = (lon * 100.0).round() / 100.0;

            let addr = item.get("address");
            let city = addr.and_then(|a| {
                a.get("city")
                    .or_else(|| a.get("town"))
                    .or_else(|| a.get("village"))
                    .or_else(|| a.get("municipality"))
                    .or_else(|| a.get("county"))
                    .and_then(|v| v.as_str())
            });
            let state = addr.and_then(|a| a.get("state").and_then(|v| v.as_str()));
            let cc = addr
                .and_then(|a| a.get("country_code").and_then(|v| v.as_str()))
                .map(|s| s.trim().to_ascii_uppercase());
            let country = addr.and_then(|a| a.get("country").and_then(|v| v.as_str()));

            let label = match (city, state, cc.as_deref(), country) {
                (Some(c), Some(s), Some(code), _)
                    if code == "US" || code == "CA" || code == "AU" =>
                {
                    format!("{c}, {s}, {code}")
                }
                (Some(c), _, Some(code), _) => format!("{c}, {code}"),
                (Some(c), _, None, Some(co)) => format!("{c}, {co}"),
                (None, Some(s), Some(code), _) => format!("{s}, {code}"),
                _ => item
                    .get("display_name")
                    .and_then(|v| v.as_str())
                    .map(|dn| {
                        dn.split(',')
                            .take(2)
                            .map(str::trim)
                            .filter(|p| !p.is_empty())
                            .collect::<Vec<_>>()
                            .join(", ")
                    })
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| q.clone()),
            };

            let detail = item
                .get("display_name")
                .and_then(|v| v.as_str())
                .unwrap_or(&label)
                .to_string();

            out.push(serde_json::json!({
                "label": label,
                "detail": detail,
                "lat": fuzzy_lat,
                "lon": fuzzy_lon,
                "country_code": cc,
            }));
        }

        Ok(out)
    }
}

fn decompress_gz_file_bounded(gz_path: &Path, out_path: &Path, max_raw_bytes: usize) -> Result<()> {
    let result = (|| -> Result<()> {
        let gz_file = std::fs::File::open(gz_path)?;
        let reader = BufReader::with_capacity(64 * 1024, gz_file);
        let decoder = GzDecoder::new(reader);
        let mut limited = decoder.take((max_raw_bytes as u64).saturating_add(1));

        let out_file = std::fs::File::create(out_path)?;
        let mut writer = BufWriter::with_capacity(64 * 1024, out_file);
        let copied = std::io::copy(&mut limited, &mut writer)
            .map_err(|e| MonarrError::Parse(format!("failed decompressing MMDB: {e}")))?;
        writer.flush()?;
        if copied > max_raw_bytes as u64 {
            return Err(MonarrError::Parse(
                "decompressed MMDB exceeds safety limit".into(),
            ));
        }
        Ok(())
    })();

    let _ = std::fs::remove_file(gz_path);
    if result.is_err() {
        let _ = std::fs::remove_file(out_path);
    }
    result
}

fn classify_peer_state(dl_bps: u64, ul_bps: u64, flags: &str) -> GlobePeerState {
    if dl_bps > 0 && ul_bps > 0 {
        GlobePeerState::Bidirectional
    } else if dl_bps > 0 {
        GlobePeerState::FeedingUs
    } else if ul_bps > 0 {
        GlobePeerState::WeFeed
    } else if flags.contains('S') {
        GlobePeerState::Snubbed
    } else {
        GlobePeerState::Choked
    }
}

async fn fetch_public_wan_ip(http: &reqwest::Client) -> Option<IpAddr> {
    if let Ok(resp) = http.get("https://1.1.1.1/cdn-cgi/trace").send().await {
        if resp.status().is_success() {
            if let Ok(body) = resp.text().await {
                if let Some(ip) = parse_cloudflare_trace_ip(&body) {
                    return Some(ip);
                }
            }
        }
    }
    if let Ok(resp) = http.get("https://api.ipify.org").send().await {
        if resp.status().is_success() {
            if let Ok(body) = resp.text().await {
                if let Ok(ip) = body.trim().parse::<IpAddr>() {
                    if !monarr_core::is_non_public_ip(ip) {
                        return Some(ip);
                    }
                }
            }
        }
    }
    None
}

fn parse_cloudflare_trace_ip(body: &str) -> Option<IpAddr> {
    for line in body.lines() {
        if let Some(raw) = line.trim().strip_prefix("ip=") {
            if let Ok(ip) = raw.trim().parse::<IpAddr>() {
                if !monarr_core::is_non_public_ip(ip) {
                    return Some(ip);
                }
            }
        }
    }
    None
}

fn parse_wan_geo_json(val: &serde_json::Value) -> Option<GlobeHomeAnchor> {
    if val.get("success").and_then(|v| v.as_bool()) == Some(false) {
        return None;
    }
    let parse_coord = |key: &str| -> Option<f64> {
        let v = val.get(key)?;
        v.as_f64()
            .or_else(|| v.as_str()?.trim().parse::<f64>().ok())
    };
    let lat = parse_coord("latitude")?;
    let lon = parse_coord("longitude")?;
    if !lat.is_finite()
        || !lon.is_finite()
        || !(-90.0..=90.0).contains(&lat)
        || !(-180.0..=180.0).contains(&lon)
        || (lat.abs() <= 0.01 && lon.abs() <= 0.01)
    {
        return None;
    }

    let city = val
        .get("city")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let cc = val
        .get("country_code")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_ascii_uppercase())
        .filter(|s| !s.is_empty());
    let country = val
        .get("country")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let label = match (city, cc.as_deref(), country) {
        (Some(c), Some(code), _) => format!("{c}, {code}"),
        (Some(c), None, Some(co)) => format!("{c}, {co}"),
        (Some(c), None, None) => c.to_string(),
        (None, Some(code), Some(co)) => format!("{co} ({code})"),
        (None, None, Some(co)) => co.to_string(),
        _ => "WAN Edge".to_string(),
    };

    Some(GlobeHomeAnchor {
        lat: (lat * 100.0).round() / 100.0,
        lon: (lon * 100.0).round() / 100.0,
        label,
        configured: true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::GzEncoder;
    use flate2::Compression;
    use serde_json::json;

    #[test]
    fn traffic_history_counts_every_byte_once_across_gaps_and_restarts() {
        let batch = |instance: &str, hash: &str, ip: &str, down: u64, up: u64| TorrentPeerBatch {
            info_hash: hash.into(),
            name: "Release".into(),
            backend: TransferBackendKind::Qbittorrent,
            instance_id: instance.into(),
            state: monarr_core::TransferState::Downloading,
            candidate_peers: 1,
            peers: vec![monarr_core::TransferPeerInfo {
                ip: ip.into(),
                port: 6881,
                client: "Peer".into(),
                progress: 0.5,
                download_rate_bps: 1,
                upload_rate_bps: 0,
                downloaded_bytes: down,
                uploaded_bytes: up,
                flags: String::new(),
                flags_desc: None,
                connection: "BT".into(),
                country: Some("US".into()),
                country_code: None,
                relevance: None,
                i2p_dest: None,
                host_name: None,
                contribution: None,
                rtt_ms: None,
                is_inbound: None,
                have_rx_count: 0,
            }],
        };
        let globe = GlobeService::init(&MonarrConfig::default());
        let read = |batches: &[TorrentPeerBatch]| {
            globe
                .collect_history_tick_rows(batches)
                .iter()
                .fold((0, 0), |(i, o), r| (i + r.bytes_in, o + r.bytes_out))
        };
        let mut private = batch("private-client", "private-hash", "9.9.9.9", 500, 20);
        private.backend = TransferBackendKind::MonarrSwarm;
        for down in [500, 600] {
            private.peers[0].downloaded_bytes = down;
            let batches = std::slice::from_ref(&private);
            let snapshot = globe.build_snapshot(
                &MonarrConfig::default(),
                batches,
                &[],
                None,
                Some(private.backend),
                None,
            );
            assert_eq!(snapshot.stats.private_swarm_peers, 1);
            assert_eq!(snapshot.stats.total_peers, 0);
            assert_eq!(snapshot.stats.total_dl_bps, 0);
            assert!(snapshot.active_backend.is_none() && snapshot.backends.is_empty());
            assert!(
                snapshot.peers.is_empty()
                    && snapshot.torrents.is_empty()
                    && snapshot.pulses.is_empty()
            );
            assert_eq!(read(batches), (0, 0));
        }
        assert!(globe.prev_live.lock().unwrap().is_empty());
        assert!(globe.prev_history.lock().unwrap().peers.is_empty());
        // Connected before this start: earlier traffic may already be recorded.
        assert_eq!(read(&[batch("a", "h1", "8.8.8.8", 5_000, 700)]), (0, 0));
        assert_eq!(read(&[batch("a", "h1", "8.8.8.8", 5_100, 750)]), (100, 50));
        // The torrent drops out of the busiest ones, or the client does not answer.
        assert_eq!(read(&[batch("a", "h2", "1.1.1.1", 40, 0)]), (40, 0));
        assert_eq!(read(&[]), (0, 0));
        assert_eq!(read(&[batch("a", "h1", "8.8.8.8", 5_300, 750)]), (200, 0));
        // A reconnected peer starts again at zero.
        assert_eq!(read(&[batch("a", "h1", "8.8.8.8", 30, 0)]), (30, 0));
        // Another client holding the same torrent keeps its own totals.
        assert_eq!(read(&[batch("b", "h1", "8.8.8.8", 9_000, 0)]), (0, 0));
        let both = [
            batch("a", "h1", "8.8.8.8", 31, 0),
            batch("b", "h1", "8.8.8.8", 9_002, 0),
        ];
        assert_eq!(read(&both), (3, 0));
        globe.forget_history_totals();
        assert_eq!(read(&[batch("a", "h1", "8.8.8.8", 900, 0)]), (0, 0));
    }

    #[test]
    fn traffic_history_drops_the_longest_unseen_peers_first() {
        let mut history = HistoryCounters::default();
        for tick in 1..=10u64 {
            let key = ("client:hash".to_string(), format!("p_{tick}"));
            history.peers.insert(key, (PrevCounter::default(), tick));
        }
        history.drop_oldest(10);
        assert_eq!(history.peers.len(), 10);
        history.drop_oldest(4);
        let mut left: Vec<u64> = history.peers.values().map(|(_, tick)| *tick).collect();
        left.sort_unstable();
        assert_eq!(left, [7, 8, 9, 10]);
        for (_, tick) in history.peers.values_mut() {
            *tick = 11;
        }
        history.tick = 11;
        history.drop_oldest(2);
        assert_eq!(history.peers.len(), 4);
    }

    #[test]
    fn decompress_gz_file_bounded_streams_and_cleans_up_temp_files() {
        let base = std::env::temp_dir().join(format!("monarr_globe_gz_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        let gz_path = base.join("valid.mmdb.gz.part");
        let out_path = base.join("valid.mmdb.tmp");
        {
            let mut enc = GzEncoder::new(Vec::new(), Compression::default());
            enc.write_all(b"hello-mmdb-stream-payload").unwrap();
            std::fs::write(&gz_path, enc.finish().unwrap()).unwrap();
        }
        decompress_gz_file_bounded(&gz_path, &out_path, 1024).unwrap();
        assert!(!gz_path.exists());
        assert_eq!(
            std::fs::read(&out_path).unwrap(),
            b"hello-mmdb-stream-payload"
        );

        // Oversize stream fails and removes both temp files.
        let gz_over = base.join("over.mmdb.gz.part");
        let out_over = base.join("over.mmdb.tmp");
        {
            let mut enc = GzEncoder::new(Vec::new(), Compression::default());
            enc.write_all(&[0x42u8; 64]).unwrap();
            std::fs::write(&gz_over, enc.finish().unwrap()).unwrap();
        }
        let err = decompress_gz_file_bounded(&gz_over, &out_over, 32).unwrap_err();
        assert!(err.to_string().contains("safety limit"));
        assert!(!gz_over.exists());
        assert!(!out_over.exists());

        // Corrupt gzip stream fails and removes both temp files.
        let gz_bad = base.join("bad.mmdb.gz.part");
        let out_bad = base.join("bad.mmdb.tmp");
        std::fs::write(&gz_bad, b"not-a-gzip-stream").unwrap();
        assert!(decompress_gz_file_bounded(&gz_bad, &out_bad, 1024).is_err());
        assert!(!gz_bad.exists());
        assert!(!out_bad.exists());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn parse_cloudflare_trace_ip_accepts_public_and_rejects_private() {
        let body = "fl=21f1\nh=1.1.1.1\nip=181.53.12.90\nts=1700000000\n";
        assert_eq!(
            parse_cloudflare_trace_ip(body),
            Some("181.53.12.90".parse().unwrap())
        );

        let priv_body = "ip=192.168.1.100\n";
        assert_eq!(parse_cloudflare_trace_ip(priv_body), None);
    }

    #[test]
    fn parse_wan_geo_json_parses_numeric_and_string_coords_and_rounds() {
        let ipwho = json!({
            "success": true,
            "city": "Medellín",
            "country": "Colombia",
            "country_code": "CO",
            "latitude": 6.2442,
            "longitude": -75.5812
        });
        let anchor = parse_wan_geo_json(&ipwho).expect("valid ipwho payload");
        assert_eq!(anchor.label, "Medellín, CO");
        assert!((anchor.lat - 6.24).abs() < 1e-6);
        assert!((anchor.lon - (-75.58)).abs() < 1e-6);
        assert!(anchor.configured);

        let geojs = json!({
            "city": "Bogotá",
            "country": "Colombia",
            "country_code": "co",
            "latitude": "4.7110",
            "longitude": "-74.0721"
        });
        let anchor2 = parse_wan_geo_json(&geojs).expect("valid geojs payload");
        assert_eq!(anchor2.label, "Bogotá, CO");
        assert!((anchor2.lat - 4.71).abs() < 1e-6);
        assert!((anchor2.lon - (-74.07)).abs() < 1e-6);

        let null_island = json!({
            "success": true,
            "latitude": 0.0,
            "longitude": 0.0
        });
        assert!(parse_wan_geo_json(&null_island).is_none());

        let failed = json!({ "success": false, "latitude": 6.24, "longitude": -75.58 });
        assert!(parse_wan_geo_json(&failed).is_none());
    }

    #[tokio::test]
    async fn detect_wan_home_is_no_op_when_opt_in_disabled() {
        let cfg = MonarrConfig::default();
        assert!(!cfg.globe.auto_detect_wan_home);
        let svc = GlobeService::init(&cfg);
        assert!(
            svc.detect_wan_home(cfg.globe.auto_detect_wan_home, true)
                .await
                .is_none(),
            "detect_wan_home must return None immediately when auto_detect_wan_home is false"
        );
        assert!(
            svc.last_wan_probe.lock().unwrap().is_none(),
            "last_wan_probe must remain None (zero external HTTP requests fired)"
        );
        assert!(!svc.has_auto_home());
        let anchor = svc.home_anchor(&cfg);
        assert!(!anchor.configured);
        assert_eq!(anchor.label, "Local Node");
    }
}
