use crate::bencode::{decode, BencodeValue};
use crate::dials::BtTuningDials;
use crate::swarm::TorrentRuntimeEntry;
use crate::telemetry::BtTelemetryCounters;
use monarr_core::{Result, TransferState};
use rand::Rng;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::net::UdpSocket;
use tokio::sync::{Notify, RwLock};
use tokio_util::sync::CancellationToken;
use tracing::debug;

const BOOTSTRAP_NODES: &[&str] = &[
    "router.bittorrent.com:6881",
    "dht.transmissionbt.com:6881",
    "router.utorrent.com:6881",
    "dht.aelitis.com:6881",
    "dht.libtorrent.org:25401",
];
const MAX_ROUTING_NODES: usize = 512;
const MAX_PENDING_TX: usize = 512;
const MAX_QUERIES_PER_ROUND: usize = 200;
const MAX_LOOKUP_CANDIDATES: usize = 128;

#[derive(Debug, Clone, Default)]
pub struct DhtOptions {
    pub ssrf_mitigation: bool,
    pub enable_bep42: bool,
    pub bind_interface: Option<String>,
    pub proxy_url: Option<String>,
}

const CRC32C_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut crc = i as u32;
        let mut j = 0;
        while j < 8 {
            if (crc & 1) != 0 {
                crc = (crc >> 1) ^ 0x82F6_3B78;
            } else {
                crc >>= 1;
            }
            j += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
};

/// Pure-safe-Rust Castagnoli CRC32C (polynomial `0x82F63B78` reflected).
pub fn crc32c(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        let idx = ((crc ^ (b as u32)) & 0xFF) as usize;
        crc = (crc >> 8) ^ CRC32C_TABLE[idx];
    }
    !crc
}

/// Compute the BEP-42 CRC32C for an IP address and low-3-bit random selector `rand_byte`.
pub fn bep42_crc(ip: IpAddr, rand_byte: u8) -> u32 {
    let r = rand_byte & 0x07;
    match crate::net_guard::canonical_ip(ip) {
        IpAddr::V4(v4) => {
            let oct = v4.octets();
            let mask = [0x03u8, 0x0f, 0x3f, 0xff];
            let mut masked = [
                oct[0] & mask[0],
                oct[1] & mask[1],
                oct[2] & mask[2],
                oct[3] & mask[3],
            ];
            masked[0] |= r << 5;
            crc32c(&masked)
        }
        IpAddr::V6(v6) => {
            let oct = v6.octets();
            let mask = [0x01u8, 0x03, 0x07, 0x0f, 0x1f, 0x3f, 0x7f, 0xff];
            let mut masked = [0u8; 8];
            for i in 0..8 {
                masked[i] = oct[i] & mask[i];
            }
            masked[0] |= r << 5;
            crc32c(&masked)
        }
    }
}

/// Verify a DHT node ID against BEP-42. Loopback/RFC1918/local IPs are exempt per spec.
pub fn bep42_is_valid_node_id(ip: IpAddr, id: &[u8; 20]) -> bool {
    if crate::net_guard::is_blocked_public_ip(ip) {
        return true;
    }
    let crc = bep42_crc(ip, id[19]);
    id[0] == ((crc >> 24) & 0xFF) as u8
        && id[1] == ((crc >> 16) & 0xFF) as u8
        && (id[2] & 0xF8) == (((crc >> 8) & 0xF8) as u8)
}

/// Generate a BEP-42 compliant 20-byte DHT node ID bound to `ip`.
pub fn bep42_generate_node_id(ip: IpAddr) -> [u8; 20] {
    let mut id = random_node_id();
    let crc = bep42_crc(ip, id[19]);
    id[0] = ((crc >> 24) & 0xFF) as u8;
    id[1] = ((crc >> 16) & 0xFF) as u8;
    id[2] = (((crc >> 8) & 0xF8) as u8) | (id[2] & 0x07);
    id
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum SubnetPrefix {
    V4([u8; 3]),
    V6([u8; 6]),
}

fn subnet_prefix(ip: IpAddr) -> SubnetPrefix {
    match crate::net_guard::canonical_ip(ip) {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            SubnetPrefix::V4([o[0], o[1], o[2]])
        }
        IpAddr::V6(v6) => {
            let o = v6.octets();
            SubnetPrefix::V6([o[0], o[1], o[2], o[3], o[4], o[5]])
        }
    }
}

struct DhtRateLimiter {
    rate_bps: f64,
    max_burst: f64,
    tokens: f64,
    last: Instant,
    dials: Option<Arc<BtTuningDials>>,
}

impl DhtRateLimiter {
    #[cfg(test)]
    fn new(rate_bps: u64) -> Self {
        Self::with_dials(rate_bps, None)
    }

    fn with_dials(rate_bps: u64, dials: Option<Arc<BtTuningDials>>) -> Self {
        let eff_rate = dials
            .as_ref()
            .map(|d| d.dht_upload_rate_limit_bps.load(Ordering::Relaxed))
            .unwrap_or(rate_bps);
        let rate = eff_rate as f64;
        let max_burst = if eff_rate == 0 {
            0.0
        } else {
            (rate * 0.5).max(1024.0)
        };
        Self {
            rate_bps: rate,
            max_burst,
            tokens: max_burst,
            last: Instant::now(),
            dials,
        }
    }

    fn sync_dynamic_rate(&mut self) {
        let Some(ref d) = self.dials else {
            return;
        };
        let target = d.dht_upload_rate_limit_bps.load(Ordering::Relaxed) as f64;
        if (target - self.rate_bps).abs() > f64::EPSILON {
            self.rate_bps = target;
            self.max_burst = if target <= 0.0 {
                0.0
            } else {
                (target * 0.5).max(1024.0)
            };
            self.tokens = self.tokens.min(self.max_burst);
        }
    }

    fn try_consume(&mut self, bytes: usize, now: Instant) -> bool {
        self.sync_dynamic_rate();
        if self.rate_bps <= 0.0 {
            return true;
        }
        if now > self.last {
            let elapsed = now.duration_since(self.last).as_secs_f64();
            self.tokens = (self.tokens + elapsed * self.rate_bps).min(self.max_burst);
            self.last = now;
        }
        let cost = bytes as f64;
        if self.tokens >= cost {
            self.tokens -= cost;
            true
        } else {
            false
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompactNode {
    pub id: [u8; 20],
    pub addr: SocketAddr,
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
struct PendingDhtQuery {
    target_addr: SocketAddr,
    info_hash: Option<[u8; 20]>,
    info_hash_hex: Option<String>,
    created_at: Instant,
}

#[derive(Debug, Clone, Copy)]
struct RoutingEntry {
    node: CompactNode,
    last_seen: Instant,
    failed_queries: u32,
}

/// Bounded Kademlia-style DHT routing table with /24 (/48 IPv6) Sybil prefix diversity and
/// liveness-first LRU eviction at `MAX_ROUTING_NODES`.
#[derive(Debug)]
struct DhtRoutingTable {
    nodes: HashMap<SocketAddr, RoutingEntry>,
    prefixes: HashMap<SubnetPrefix, SocketAddr>,
    max_nodes: usize,
}

impl DhtRoutingTable {
    fn new(max_nodes: usize) -> Self {
        Self {
            nodes: HashMap::new(),
            prefixes: HashMap::new(),
            max_nodes: max_nodes.max(1),
        }
    }

    fn len(&self) -> usize {
        self.nodes.len()
    }

    #[cfg(test)]
    fn contains(&self, addr: &SocketAddr) -> bool {
        self.nodes.contains_key(addr)
    }

    fn values(&self) -> impl Iterator<Item = &CompactNode> {
        self.nodes.values().map(|e| &e.node)
    }

    fn keys(&self) -> impl Iterator<Item = &SocketAddr> {
        self.nodes.keys()
    }

    fn touch_alive(&mut self, addr: SocketAddr, now: Instant) {
        if let Some(entry) = self.nodes.get_mut(&addr) {
            entry.last_seen = now;
            entry.failed_queries = 0;
        }
    }

    fn mark_timeout(&mut self, addr: SocketAddr) {
        if let Some(entry) = self.nodes.get_mut(&addr) {
            entry.failed_queries = entry.failed_queries.saturating_add(1);
        }
    }

    fn remove_addr(&mut self, addr: &SocketAddr) {
        if let Some(removed) = self.nodes.remove(addr) {
            let pfx = subnet_prefix(removed.node.addr.ip());
            if self.prefixes.get(&pfx) == Some(addr) {
                self.prefixes.remove(&pfx);
            }
        }
    }

    /// Insert `node` (or refresh if already known). When full, evicts the node with the most
    /// failed queries (breaking ties by oldest `last_seen` LRU).
    fn insert_or_replace(&mut self, node: CompactNode, now: Instant) -> bool {
        if let Some(existing) = self.nodes.get_mut(&node.addr) {
            existing.node = node;
            existing.last_seen = now;
            existing.failed_queries = 0;
            return true;
        }
        let pfx = subnet_prefix(node.addr.ip());
        if let Some(&existing_addr) = self.prefixes.get(&pfx) {
            // Only replace an existing node in the same /24 (/48) prefix if it has failed queries.
            let stale = self
                .nodes
                .get(&existing_addr)
                .is_some_and(|e| e.failed_queries > 0);
            if !stale {
                return false;
            }
            self.remove_addr(&existing_addr);
        }
        if self.nodes.len() >= self.max_nodes {
            let victim = self
                .nodes
                .iter()
                .max_by(|(_, a), (_, b)| {
                    a.failed_queries
                        .cmp(&b.failed_queries)
                        .then_with(|| b.last_seen.cmp(&a.last_seen))
                })
                .map(|(&addr, _)| addr);
            if let Some(v_addr) = victim {
                self.remove_addr(&v_addr);
            } else {
                return false;
            }
        }
        self.nodes.insert(
            node.addr,
            RoutingEntry {
                node,
                last_seen: now,
                failed_queries: 0,
            },
        );
        self.prefixes.insert(pfx, node.addr);
        true
    }
}

/// Match an incoming KRPC response against `pending` requiring BOTH `tx_id` and source-IP
/// equivalence. Never consumes a pending entry on a spoofed source IP.
fn take_verified_pending(
    pending: &mut HashMap<Vec<u8>, PendingDhtQuery>,
    tx_id: &[u8],
    from: SocketAddr,
) -> Option<PendingDhtQuery> {
    let matches_ip = pending.get(tx_id).is_some_and(|pq| {
        crate::net_guard::canonical_ip(pq.target_addr.ip())
            == crate::net_guard::canonical_ip(from.ip())
    });
    if !matches_ip {
        return None;
    }
    pending.remove(tx_id)
}

#[allow(clippy::too_many_arguments)]
fn apply_verified_krpc_response(
    resp: KrpcParsedResponse,
    from: SocketAddr,
    now: Instant,
    pending: &mut HashMap<Vec<u8>, PendingDhtQuery>,
    routing: &mut DhtRoutingTable,
    ext_ip_votes: &mut HashMap<SubnetPrefix, IpAddr>,
    bound_external_ip: &mut Option<IpAddr>,
    node_id: &mut [u8; 20],
    opts: &DhtOptions,
    telemetry: &BtTelemetryCounters,
) -> Option<(PendingDhtQuery, Vec<CompactNode>, Vec<SocketAddr>)> {
    let pq = take_verified_pending(pending, &resp.tx_id, from)?;
    routing.touch_alive(from, now);
    if opts.enable_bep42 {
        if let Some(reported_ip) = resp.external_ip {
            if !crate::net_guard::is_blocked_public_ip(reported_ip) {
                let voter = subnet_prefix(from.ip());
                ext_ip_votes.insert(voter, reported_ip);
                let count = ext_ip_votes.values().filter(|&&v| v == reported_ip).count();
                if count >= 3 && *bound_external_ip != Some(reported_ip) {
                    *node_id = bep42_generate_node_id(reported_ip);
                    *bound_external_ip = Some(reported_ip);
                }
                if ext_ip_votes.len() > 128 {
                    ext_ip_votes.clear();
                }
            }
        }
    }
    let safe_nodes: Vec<CompactNode> = resp
        .nodes
        .into_iter()
        .filter(|node| {
            if crate::net_guard::validate_peer_addr(node.addr, opts.ssrf_mitigation).is_err() {
                telemetry.ssrf_blocks.fetch_add(1, Ordering::Relaxed);
                return false;
            }
            if opts.enable_bep42 && !bep42_is_valid_node_id(node.addr.ip(), &node.id) {
                telemetry.dht_bep42_rejected.fetch_add(1, Ordering::Relaxed);
                return false;
            }
            true
        })
        .collect();
    for node in &safe_nodes {
        routing.insert_or_replace(*node, now);
    }
    Some((pq, safe_nodes, resp.peers))
}

struct ActiveLookup {
    info_hash: [u8; 20],
    info_hash_hex: String,
    candidates: Vec<([u8; 20], SocketAddr)>,
    queried: HashSet<SocketAddr>,
    queries_sent: usize,
    started_at: Instant,
}

impl ActiveLookup {
    fn is_exhausted(&self, now: Instant, pending: &HashMap<Vec<u8>, PendingDhtQuery>) -> bool {
        if !self.candidates.is_empty() && self.queries_sent < MAX_QUERIES_PER_ROUND {
            return false;
        }
        now.saturating_duration_since(self.started_at) >= Duration::from_millis(1500)
            || !pending
                .values()
                .any(|p| p.info_hash == Some(self.info_hash))
    }
}

pub fn random_node_id() -> [u8; 20] {
    let mut id = [0u8; 20];
    rand::thread_rng().fill(&mut id);
    id
}

pub fn xor_distance(a: &[u8; 20], b: &[u8; 20]) -> [u8; 20] {
    let mut out = [0u8; 20];
    for (slot, (&x, &y)) in out.iter_mut().zip(a.iter().zip(b.iter())) {
        *slot = x ^ y;
    }
    out
}

pub fn encode_find_node(tx_id: &[u8], node_id: &[u8; 20], target: &[u8; 20]) -> Vec<u8> {
    let mut a = BTreeMap::new();
    a.insert(b"id".to_vec(), BencodeValue::Bytes(node_id.to_vec()));
    a.insert(b"target".to_vec(), BencodeValue::Bytes(target.to_vec()));
    let mut root = BTreeMap::new();
    root.insert(b"t".to_vec(), BencodeValue::Bytes(tx_id.to_vec()));
    root.insert(b"y".to_vec(), BencodeValue::Bytes(b"q".to_vec()));
    root.insert(b"q".to_vec(), BencodeValue::Bytes(b"find_node".to_vec()));
    root.insert(b"a".to_vec(), BencodeValue::Dict(a));
    BencodeValue::Dict(root).encode()
}

pub fn encode_get_peers(tx_id: &[u8], node_id: &[u8; 20], info_hash: &[u8; 20]) -> Vec<u8> {
    let mut a = BTreeMap::new();
    a.insert(b"id".to_vec(), BencodeValue::Bytes(node_id.to_vec()));
    a.insert(
        b"info_hash".to_vec(),
        BencodeValue::Bytes(info_hash.to_vec()),
    );
    let mut root = BTreeMap::new();
    root.insert(b"t".to_vec(), BencodeValue::Bytes(tx_id.to_vec()));
    root.insert(b"y".to_vec(), BencodeValue::Bytes(b"q".to_vec()));
    root.insert(b"q".to_vec(), BencodeValue::Bytes(b"get_peers".to_vec()));
    root.insert(b"a".to_vec(), BencodeValue::Dict(a));
    BencodeValue::Dict(root).encode()
}

pub fn parse_compact_nodes(raw: &[u8]) -> Vec<CompactNode> {
    let mut out = Vec::new();
    for chunk in raw.chunks_exact(26) {
        let mut id = [0u8; 20];
        id.copy_from_slice(&chunk[..20]);
        let ip = Ipv4Addr::new(chunk[20], chunk[21], chunk[22], chunk[23]);
        let port = u16::from_be_bytes([chunk[24], chunk[25]]);
        if port > 0 && !ip.is_unspecified() {
            out.push(CompactNode {
                id,
                addr: SocketAddr::new(IpAddr::V4(ip), port),
            });
        }
    }
    out
}

pub fn parse_compact_values(list: &[BencodeValue]) -> Vec<SocketAddr> {
    let mut out = Vec::new();
    for item in list {
        if let Some(b) = item.as_bytes() {
            if b.len() == 6 {
                let ip = Ipv4Addr::new(b[0], b[1], b[2], b[3]);
                let port = u16::from_be_bytes([b[4], b[5]]);
                if port > 0 && !ip.is_unspecified() {
                    out.push(SocketAddr::new(IpAddr::V4(ip), port));
                }
            }
        }
    }
    out
}

pub struct KrpcParsedResponse {
    pub tx_id: Vec<u8>,
    pub nodes: Vec<CompactNode>,
    pub peers: Vec<SocketAddr>,
    pub external_ip: Option<IpAddr>,
}

fn parse_krpc_external_ip(raw: &[u8]) -> Option<IpAddr> {
    if raw.len() == 6 || raw.len() == 4 {
        let ip = Ipv4Addr::new(raw[0], raw[1], raw[2], raw[3]);
        if !ip.is_unspecified() {
            return Some(IpAddr::V4(ip));
        }
    } else if raw.len() == 18 || raw.len() == 16 {
        let mut oct = [0u8; 16];
        oct.copy_from_slice(&raw[..16]);
        let ip = Ipv6Addr::from(oct);
        if !ip.is_unspecified() {
            return Some(IpAddr::V6(ip));
        }
    }
    None
}

pub fn parse_krpc_response(raw: &[u8]) -> Result<Option<KrpcParsedResponse>> {
    let val = decode(raw)?;
    let y = val.dict_get("y").and_then(BencodeValue::as_str);
    if y != Some("r") {
        return Ok(None);
    }
    let tx_id = val
        .dict_get("t")
        .and_then(BencodeValue::as_bytes)
        .unwrap_or(&[])
        .to_vec();
    let external_ip = val
        .dict_get("ip")
        .and_then(BencodeValue::as_bytes)
        .and_then(parse_krpc_external_ip);
    let Some(r) = val.dict_get("r") else {
        return Ok(None);
    };
    let nodes = r
        .dict_get("nodes")
        .and_then(BencodeValue::as_bytes)
        .map(parse_compact_nodes)
        .unwrap_or_default();
    let peers = r
        .dict_get("values")
        .and_then(BencodeValue::as_list)
        .map(parse_compact_values)
        .unwrap_or_default();
    Ok(Some(KrpcParsedResponse {
        tx_id,
        nodes,
        peers,
        external_ip,
    }))
}

struct DhtRunningGuard(Arc<AtomicBool>);

impl Drop for DhtRunningGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

#[allow(clippy::too_many_arguments)]
async fn dispatch_lookup_batch(
    sock: &UdpSocket,
    node_id: &[u8; 20],
    lookup: &mut ActiveLookup,
    pending: &mut HashMap<Vec<u8>, PendingDhtQuery>,
    telemetry: &BtTelemetryCounters,
    tx_seq: &mut u32,
    alpha: usize,
    strict_private_mode: &AtomicBool,
    cancel: &CancellationToken,
    rate_limiter: &mut DhtRateLimiter,
) {
    let now = Instant::now();
    let mut sent = 0usize;
    let mut batch: Vec<(SocketAddr, Vec<u8>, Vec<u8>)> = Vec::with_capacity(alpha);
    while sent < alpha
        && lookup.queries_sent < MAX_QUERIES_PER_ROUND
        && !lookup.candidates.is_empty()
    {
        let (_, addr) = lookup.candidates[0];
        if lookup.queried.contains(&addr) {
            lookup.candidates.remove(0);
            continue;
        }
        *tx_seq = tx_seq.wrapping_add(1);
        let tx = tx_seq.to_be_bytes().to_vec();
        let pkt = encode_get_peers(&tx, node_id, &lookup.info_hash);
        if !rate_limiter.try_consume(pkt.len(), now) {
            break;
        }
        lookup.candidates.remove(0);
        lookup.queried.insert(addr);
        lookup.queries_sent += 1;
        batch.push((addr, tx, pkt));
        sent += 1;
    }
    for (addr, tx, pkt) in batch {
        if strict_private_mode.load(Ordering::SeqCst) || cancel.is_cancelled() {
            break;
        }
        if pending.len() < MAX_PENDING_TX {
            pending.insert(
                tx,
                PendingDhtQuery {
                    target_addr: addr,
                    info_hash: Some(lookup.info_hash),
                    info_hash_hex: Some(lookup.info_hash_hex.clone()),
                    created_at: now,
                },
            );
        }
        if sock.send_to(&pkt, addr).await.is_ok() {
            telemetry.dht_queries_sent.fetch_add(1, Ordering::Relaxed);
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn launch_missing_lookups(
    sock: &UdpSocket,
    node_id: &[u8; 20],
    bootstrap_addrs: &[SocketAddr],
    routing: &DhtRoutingTable,
    lookups: &mut HashMap<[u8; 20], ActiveLookup>,
    last_lookup_at: &mut HashMap<[u8; 20], Instant>,
    pending: &mut HashMap<Vec<u8>, PendingDhtQuery>,
    entries: &RwLock<HashMap<String, Arc<TorrentRuntimeEntry>>>,
    telemetry: &BtTelemetryCounters,
    tx_seq: &mut u32,
    strict_private_mode: &AtomicBool,
    cancel: &CancellationToken,
    rate_limiter: &mut DhtRateLimiter,
) {
    let now = Instant::now();
    last_lookup_at.retain(|_, ts| now.saturating_duration_since(*ts) < Duration::from_secs(300));
    let targets_snapshot: Vec<(Arc<TorrentRuntimeEntry>, usize, usize)> = entries
        .read()
        .await
        .values()
        .filter_map(|e| {
            let policy = e.policy();
            let state = e.current_state();
            if !policy.dht_enabled
                || policy.is_private
                || !matches!(
                    state,
                    TransferState::Downloading | TransferState::FetchingMetadata
                )
            {
                return None;
            }
            let unchoked_active = e
                .peers
                .lock()
                .map(|g| {
                    g.values()
                        .filter(|p| p.am_interested && !p.peer_choking)
                        .count()
                })
                .unwrap_or(0);
            let cand_count = e.peer_candidates.lock().map(|q| q.len()).unwrap_or(0);
            if unchoked_active < 20 && cand_count < 120 {
                Some((Arc::clone(e), unchoked_active, cand_count))
            } else {
                None
            }
        })
        .collect();

    for (entry, unchoked_active, cand_count) in targets_snapshot {
        if strict_private_mode.load(Ordering::SeqCst) || cancel.is_cancelled() {
            break;
        }
        let meta = entry.metainfo_arc();
        let ih = meta.info_hash_v1;
        if lookups.contains_key(&ih) {
            continue;
        }
        let cooldown = if unchoked_active >= 4 || cand_count >= 20 {
            Duration::from_secs(30)
        } else {
            Duration::from_secs(8)
        };
        if last_lookup_at
            .get(&ih)
            .is_some_and(|prev| now.saturating_duration_since(*prev) < cooldown)
        {
            continue;
        }
        last_lookup_at.insert(ih, now);
        let mut candidates: Vec<([u8; 20], SocketAddr)> = routing
            .values()
            .map(|node| (xor_distance(&node.id, &ih), node.addr))
            .collect();
        candidates.sort_by(|a, b| a.0.cmp(&b.0));
        candidates.truncate(32);
        for &baddr in bootstrap_addrs {
            if !candidates.iter().any(|(_, a)| *a == baddr) {
                candidates.push(([0xFFu8; 20], baddr));
            }
        }
        let mut lookup = ActiveLookup {
            info_hash: ih,
            info_hash_hex: meta.info_hash_v1_hex.clone(),
            candidates,
            queried: HashSet::new(),
            queries_sent: 0,
            started_at: now,
        };
        dispatch_lookup_batch(
            sock,
            node_id,
            &mut lookup,
            pending,
            telemetry,
            tx_seq,
            12,
            strict_private_mode,
            cancel,
            rate_limiter,
        )
        .await;
        lookups.insert(ih, lookup);
    }
}

#[allow(clippy::too_many_arguments)]
pub fn spawn_dht_loop(
    cancel: CancellationToken,
    strict_private_mode: Arc<AtomicBool>,
    dht_socket_running: Arc<AtomicBool>,
    entries: Arc<RwLock<HashMap<String, Arc<TorrentRuntimeEntry>>>>,
    telemetry: Arc<BtTelemetryCounters>,
    listen_port: u16,
    dht_upload_rate_limit_bps: u64,
    dht_notify: Arc<Notify>,
    dials: Arc<BtTuningDials>,
    opts: DhtOptions,
) -> Result<()> {
    if strict_private_mode.load(Ordering::SeqCst)
        || cancel.is_cancelled()
        || crate::net_guard::non_empty_opt(opts.proxy_url.as_deref()).is_some()
    {
        dht_socket_running.store(false, Ordering::SeqCst);
        return Ok(());
    }
    let sock = match crate::net_guard::bind_udp_socket(
        "0.0.0.0:0".parse().expect("valid dht bind addr"),
        opts.bind_interface.as_deref(),
    ) {
        Ok(s) => s,
        Err(e) => {
            if e.to_string()
                .to_ascii_lowercase()
                .contains("vpn kill-switch")
            {
                telemetry
                    .vpn_kill_switch_blocks
                    .fetch_add(1, Ordering::Relaxed);
            }
            return Err(e);
        }
    };
    dht_socket_running.store(true, Ordering::SeqCst);
    let guard = DhtRunningGuard(Arc::clone(&dht_socket_running));
    let mut node_id = random_node_id();
    let mut bound_external_ip: Option<IpAddr> = None;
    let mut ext_ip_votes: HashMap<SubnetPrefix, IpAddr> = HashMap::new();

    tokio::spawn(async move {
        let _guard = guard;
        let mut bootstrap_addrs: Vec<SocketAddr> = Vec::new();
        let mut routing = DhtRoutingTable::new(MAX_ROUTING_NODES);
        let mut pending: HashMap<Vec<u8>, PendingDhtQuery> = HashMap::new();
        let mut lookups: HashMap<[u8; 20], ActiveLookup> = HashMap::new();
        let mut last_lookup_at: HashMap<[u8; 20], Instant> = HashMap::new();
        let mut tx_seq: u32 = 1;
        let mut bootstrap_sent: usize = 0;
        let mut rate_limiter =
            DhtRateLimiter::with_dials(dht_upload_rate_limit_bps, Some(Arc::clone(&dials)));

        if !strict_private_mode.load(Ordering::SeqCst) && !cancel.is_cancelled() {
            let mut dns_set: tokio::task::JoinSet<Vec<SocketAddr>> = tokio::task::JoinSet::new();
            for &host in BOOTSTRAP_NODES {
                dns_set.spawn(async move {
                    match tokio::net::lookup_host(host).await {
                        Ok(resolved) => resolved.filter(|a| a.is_ipv4()).collect(),
                        Err(_) => Vec::new(),
                    }
                });
            }
            let mut deadline = tokio::time::Instant::now() + Duration::from_millis(1200);
            let mut shortened = false;
            while !dns_set.is_empty() {
                if strict_private_mode.load(Ordering::SeqCst) || cancel.is_cancelled() {
                    dns_set.abort_all();
                    break;
                }
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                if remaining.is_zero() {
                    dns_set.abort_all();
                    break;
                }
                tokio::select! {
                    _ = cancel.cancelled() => {
                        dns_set.abort_all();
                        break;
                    }
                    joined = tokio::time::timeout(remaining, dns_set.join_next()) => {
                        match joined {
                            Ok(Some(Ok(addrs))) => {
                                let now_dns = Instant::now();
                                for addr in addrs {
                                    if crate::net_guard::validate_peer_addr(addr, opts.ssrf_mitigation).is_err() {
                                        telemetry.ssrf_blocks.fetch_add(1, Ordering::Relaxed);
                                        continue;
                                    }
                                    if !bootstrap_addrs.contains(&addr) {
                                        bootstrap_addrs.push(addr);
                                        if bootstrap_sent < 5 {
                                            bootstrap_sent += 1;
                                            tx_seq = tx_seq.wrapping_add(1);
                                            let tx = tx_seq.to_be_bytes().to_vec();
                                            let pkt = encode_find_node(&tx, &node_id, &random_node_id());
                                            if rate_limiter.try_consume(pkt.len(), now_dns) {
                                                if pending.len() < MAX_PENDING_TX {
                                                    pending.insert(
                                                        tx,
                                                        PendingDhtQuery {
                                                            target_addr: addr,
                                                            info_hash: None,
                                                            info_hash_hex: None,
                                                            created_at: now_dns,
                                                        },
                                                    );
                                                }
                                                if sock.send_to(&pkt, addr).await.is_ok() {
                                                    telemetry.dht_queries_sent.fetch_add(1, Ordering::Relaxed);
                                                }
                                            }
                                        }
                                    }
                                }
                                if !shortened && !bootstrap_addrs.is_empty() {
                                    shortened = true;
                                    let quick_cap =
                                        tokio::time::Instant::now() + Duration::from_millis(200);
                                    if quick_cap < deadline {
                                        deadline = quick_cap;
                                    }
                                }
                            }
                            Ok(Some(Err(_))) => {}
                            Ok(None) => break,
                            Err(_) => {
                                dns_set.abort_all();
                                break;
                            }
                        }
                    }
                }
            }
        }

        let mut buf = vec![0u8; 4096];
        let mut tick = tokio::time::interval(Duration::from_secs(2));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut pump_tick = tokio::time::interval(Duration::from_millis(250));
        pump_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut tick_count: u64 = 0;

        loop {
            if strict_private_mode.load(Ordering::SeqCst) || cancel.is_cancelled() {
                break;
            }
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = dht_notify.notified() => {
                    if strict_private_mode.load(Ordering::SeqCst) {
                        break;
                    }
                    launch_missing_lookups(
                        &sock,
                        &node_id,
                        &bootstrap_addrs,
                        &routing,
                        &mut lookups,
                        &mut last_lookup_at,
                        &mut pending,
                        &entries,
                        &telemetry,
                        &mut tx_seq,
                        &strict_private_mode,
                        &cancel,
                        &mut rate_limiter,
                    )
                    .await;
                }
                _ = pump_tick.tick(), if !lookups.is_empty() => {
                    if strict_private_mode.load(Ordering::SeqCst) {
                        break;
                    }
                    let now = Instant::now();
                    for lookup in lookups.values_mut() {
                        if !lookup.candidates.is_empty() && lookup.queries_sent < MAX_QUERIES_PER_ROUND {
                            dispatch_lookup_batch(
                                &sock,
                                &node_id,
                                lookup,
                                &mut pending,
                                &telemetry,
                                &mut tx_seq,
                                6,
                                &strict_private_mode,
                                &cancel,
                                &mut rate_limiter,
                            ).await;
                        }
                    }
                    lookups.retain(|_, l| !l.is_exhausted(now, &pending));
                }
                recv = sock.recv_from(&mut buf) => {
                    if strict_private_mode.load(Ordering::SeqCst) {
                        break;
                    }
                    if let Ok((n, from)) = recv {
                        if let Ok(Some(resp)) = parse_krpc_response(&buf[..n]) {
                            let now_rx = Instant::now();
                            let Some((pq, safe_nodes, resp_peers)) = apply_verified_krpc_response(
                                resp,
                                from,
                                now_rx,
                                &mut pending,
                                &mut routing,
                                &mut ext_ip_votes,
                                &mut bound_external_ip,
                                &mut node_id,
                                &opts,
                                &telemetry,
                            ) else {
                                continue;
                            };
                            if let PendingDhtQuery { info_hash: Some(ih), info_hash_hex: Some(hash), .. } = pq {
                                if !resp_peers.is_empty() {
                                    let safe_peers: Vec<SocketAddr> = resp_peers
                                        .into_iter()
                                        .filter(|&a| {
                                            match crate::net_guard::validate_peer_addr(
                                                a,
                                                opts.ssrf_mitigation,
                                            ) {
                                                Ok(()) => true,
                                                Err(_) => {
                                                    telemetry.ssrf_blocks.fetch_add(1, Ordering::Relaxed);
                                                    false
                                                }
                                            }
                                        })
                                        .collect();
                                    let entry_opt = entries.read().await.get(&hash).cloned();
                                    if let Some(entry) = entry_opt {
                                        let policy = entry.policy();
                                        if policy.dht_enabled
                                            && !policy.is_private
                                            && !strict_private_mode.load(Ordering::SeqCst)
                                            && !safe_peers.is_empty()
                                        {
                                            let interleave_k = dials
                                                .dht_interleave_front_k
                                                .load(Ordering::Relaxed)
                                                as usize;
                                            let added = entry.merge_dht_candidates(
                                                &safe_peers,
                                                listen_port,
                                                interleave_k,
                                            );
                                            if added > 0 {
                                                telemetry.dht_peers_discovered.fetch_add(added as u64, Ordering::Relaxed);
                                            }
                                        }
                                    }
                                }
                                if let Some(lookup) = lookups.get_mut(&ih) {
                                    if lookup.queries_sent < MAX_QUERIES_PER_ROUND {
                                        if !safe_nodes.is_empty() {
                                            for node in &safe_nodes {
                                                if !lookup.queried.contains(&node.addr)
                                                    && !lookup.candidates.iter().any(|(_, a)| *a == node.addr)
                                                {
                                                    let dist = xor_distance(&node.id, &ih);
                                                    lookup.candidates.push((dist, node.addr));
                                                }
                                            }
                                            lookup.candidates.sort_by(|a, b| a.0.cmp(&b.0));
                                            lookup.candidates.truncate(MAX_LOOKUP_CANDIDATES);
                                            dispatch_lookup_batch(
                                                &sock,
                                                &node_id,
                                                lookup,
                                                &mut pending,
                                                &telemetry,
                                                &mut tx_seq,
                                                6,
                                                &strict_private_mode,
                                                &cancel,
                                                &mut rate_limiter,
                                            ).await;
                                        } else if !lookup.candidates.is_empty() {
                                            dispatch_lookup_batch(
                                                &sock,
                                                &node_id,
                                                lookup,
                                                &mut pending,
                                                &telemetry,
                                                &mut tx_seq,
                                                4,
                                                &strict_private_mode,
                                                &cancel,
                                                &mut rate_limiter,
                                            ).await;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                _ = tick.tick() => {
                    if strict_private_mode.load(Ordering::SeqCst) {
                        break;
                    }
                    tick_count = tick_count.wrapping_add(1);
                    let now = Instant::now();
                    pending.retain(|_, v| {
                        let keep = now.saturating_duration_since(v.created_at) < Duration::from_secs(30);
                        if !keep {
                            routing.mark_timeout(v.target_addr);
                        }
                        keep
                    });
                    lookups.retain(|_, l| {
                        now.saturating_duration_since(l.started_at) < Duration::from_secs(15)
                            && !l.is_exhausted(now, &pending)
                    });

                    if routing.len() < 128
                        && tick_count % 4 == 1
                        && (lookups.is_empty() || routing.len() < 16)
                    {
                        let skip_off = (tick_count as usize * 6) % routing.len().max(1);
                        let mut targets: Vec<SocketAddr> = bootstrap_addrs.iter().copied().take(5).collect();
                        targets.extend(routing.keys().copied().skip(skip_off).take(6));
                        for addr in targets {
                            tx_seq = tx_seq.wrapping_add(1);
                            let tx = tx_seq.to_be_bytes().to_vec();
                            let pkt = encode_find_node(&tx, &node_id, &random_node_id());
                            if !rate_limiter.try_consume(pkt.len(), now) {
                                break;
                            }
                            if pending.len() < MAX_PENDING_TX {
                                pending.insert(tx, PendingDhtQuery {
                                    target_addr: addr,
                                    info_hash: None,
                                    info_hash_hex: None,
                                    created_at: now,
                                });
                            }
                            if sock.send_to(&pkt, addr).await.is_ok() {
                                telemetry.dht_queries_sent.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                    }

                    launch_missing_lookups(
                        &sock,
                        &node_id,
                        &bootstrap_addrs,
                        &routing,
                        &mut lookups,
                        &mut last_lookup_at,
                        &mut pending,
                        &entries,
                        &telemetry,
                        &mut tx_seq,
                        &strict_private_mode,
                        &cancel,
                        &mut rate_limiter,
                    )
                    .await;
                }
            }
        }
        drop(sock);
        dht_socket_running.store(false, Ordering::SeqCst);
        debug!("public DHT node stopped and UDP socket closed");
    });

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_and_parses_krpc_find_node_and_get_peers_compact_replies() {
        let nid = [0x11u8; 20];
        let target = [0x22u8; 20];
        let q = encode_get_peers(b"tx01", &nid, &target);
        let decoded_q = decode(&q).unwrap();
        assert_eq!(
            decoded_q.dict_get("q").and_then(BencodeValue::as_str),
            Some("get_peers")
        );

        let mut node_blob = Vec::new();
        node_blob.extend_from_slice(&[0x33u8; 20]);
        node_blob.extend_from_slice(&[203, 0, 113, 44]);
        node_blob.extend_from_slice(&6881u16.to_be_bytes());

        let mut peer_blob = Vec::new();
        peer_blob.extend_from_slice(&[198, 51, 100, 7]);
        peer_blob.extend_from_slice(&51413u16.to_be_bytes());

        let mut r = BTreeMap::new();
        r.insert(b"id".to_vec(), BencodeValue::Bytes(vec![0x44; 20]));
        r.insert(b"nodes".to_vec(), BencodeValue::Bytes(node_blob));
        r.insert(
            b"values".to_vec(),
            BencodeValue::List(vec![BencodeValue::Bytes(peer_blob)]),
        );
        let mut resp = BTreeMap::new();
        resp.insert(b"t".to_vec(), BencodeValue::Bytes(b"tx01".to_vec()));
        resp.insert(b"y".to_vec(), BencodeValue::Bytes(b"r".to_vec()));
        resp.insert(b"r".to_vec(), BencodeValue::Dict(r));

        let parsed = parse_krpc_response(&BencodeValue::Dict(resp).encode())
            .unwrap()
            .unwrap();
        assert_eq!(parsed.tx_id, b"tx01");
        assert_eq!(
            parsed.nodes,
            vec![CompactNode {
                id: [0x33u8; 20],
                addr: "203.0.113.44:6881".parse().unwrap(),
            }]
        );
        assert_eq!(parsed.peers, vec!["198.51.100.7:51413".parse().unwrap()]);
    }

    #[test]
    fn xor_distance_orders_closer_kademlia_nodes_first() {
        let target = [0xAAu8; 20];
        let mut near_id = target;
        near_id[19] ^= 0x01; // distance = 0000...01
        let mut far_id = target;
        far_id[0] ^= 0x80; // distance = 8000...00

        let near_dist = xor_distance(&near_id, &target);
        let far_dist = xor_distance(&far_id, &target);
        assert!(near_dist < far_dist);
    }

    #[test]
    fn values_only_krpc_reply_parses_peers_with_empty_nodes() {
        let mut p1 = vec![198, 51, 100, 11];
        p1.extend_from_slice(&6881u16.to_be_bytes());
        let mut p2 = vec![203, 0, 113, 22];
        p2.extend_from_slice(&51413u16.to_be_bytes());

        let mut r = BTreeMap::new();
        r.insert(b"id".to_vec(), BencodeValue::Bytes(vec![0x55; 20]));
        r.insert(
            b"values".to_vec(),
            BencodeValue::List(vec![BencodeValue::Bytes(p1), BencodeValue::Bytes(p2)]),
        );
        let mut resp = BTreeMap::new();
        resp.insert(b"t".to_vec(), BencodeValue::Bytes(b"v1".to_vec()));
        resp.insert(b"y".to_vec(), BencodeValue::Bytes(b"r".to_vec()));
        resp.insert(b"r".to_vec(), BencodeValue::Dict(r));

        let parsed = parse_krpc_response(&BencodeValue::Dict(resp).encode())
            .unwrap()
            .unwrap();
        assert!(parsed.nodes.is_empty());
        assert_eq!(parsed.peers.len(), 2);
        assert_eq!(parsed.peers[0], "198.51.100.11:6881".parse().unwrap());
    }

    #[test]
    fn exhausted_active_lookup_clears_when_candidates_and_pending_empty() {
        let ih = [0x99u8; 20];
        let lookup = ActiveLookup {
            info_hash: ih,
            info_hash_hex: "99".repeat(20),
            candidates: Vec::new(),
            queried: HashSet::new(),
            queries_sent: 2,
            started_at: Instant::now(),
        };
        let mut pending = HashMap::new();
        assert!(lookup.is_exhausted(Instant::now(), &pending));
        pending.insert(
            vec![1],
            PendingDhtQuery {
                target_addr: "198.51.100.1:6881".parse().unwrap(),
                info_hash: Some(ih),
                info_hash_hex: None,
                created_at: Instant::now(),
            },
        );
        assert!(!lookup.is_exhausted(Instant::now(), &pending));
    }

    #[test]
    fn dht_rate_limiter_enforces_byte_budget() {
        let mut lim = DhtRateLimiter::new(8000);
        let t0 = lim.last;
        // Max burst for 8000 B/s is 4000 B (0.5s): 40 x 100 B = 4000 B allowed, 41st denied.
        for _ in 0..40 {
            assert!(lim.try_consume(100, t0));
        }
        assert!(!lim.try_consume(100, t0));

        // After 500 ms, 4000 B refills cleanly.
        let t1 = t0 + Duration::from_millis(500);
        assert!(lim.try_consume(100, t1));
    }

    #[test]
    fn crc32c_and_bep42_node_id_generation_and_validation() {
        assert_eq!(crc32c(b"123456789"), 0xE306_9283);

        let pub_v4 = IpAddr::V4(Ipv4Addr::new(124, 31, 75, 21));
        let valid_v4 = bep42_generate_node_id(pub_v4);
        assert!(bep42_is_valid_node_id(pub_v4, &valid_v4));
        let mut forged = valid_v4;
        forged[0] ^= 0xFF;
        assert!(!bep42_is_valid_node_id(pub_v4, &forged));

        let pub_v6: IpAddr = "2606:4700:4700::1111".parse().unwrap();
        let valid_v6 = bep42_generate_node_id(pub_v6);
        assert!(bep42_is_valid_node_id(pub_v6, &valid_v6));

        // RFC1918/loopback IPs remain exempt per BEP-42.
        let lan = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 5));
        assert!(bep42_is_valid_node_id(lan, &[0xAAu8; 20]));

        // Same /24 collides in subnet_prefix Sybil cap; distinct /24 does not.
        assert_eq!(
            subnet_prefix(IpAddr::V4(Ipv4Addr::new(93, 184, 216, 10))),
            subnet_prefix(IpAddr::V4(Ipv4Addr::new(93, 184, 216, 99)))
        );
        assert_ne!(
            subnet_prefix(IpAddr::V4(Ipv4Addr::new(93, 184, 216, 10))),
            subnet_prefix(IpAddr::V4(Ipv4Addr::new(93, 184, 217, 10)))
        );
    }

    #[test]
    fn krpc_response_parses_external_ip() {
        let mut r = BTreeMap::new();
        r.insert(b"id".to_vec(), BencodeValue::Bytes(vec![0x55; 20]));
        let mut resp = BTreeMap::new();
        resp.insert(b"t".to_vec(), BencodeValue::Bytes(b"ip1".to_vec()));
        resp.insert(b"y".to_vec(), BencodeValue::Bytes(b"r".to_vec()));
        resp.insert(
            b"ip".to_vec(),
            BencodeValue::Bytes(vec![93, 184, 216, 34, 0x1A, 0xE1]),
        );
        resp.insert(b"r".to_vec(), BencodeValue::Dict(r));
        let parsed = parse_krpc_response(&BencodeValue::Dict(resp).encode())
            .unwrap()
            .unwrap();
        assert_eq!(
            parsed.external_ip,
            Some(IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)))
        );
    }

    #[test]
    fn unsolicited_and_ip_mismatched_krpc_replies_never_mutate_routing_or_bep42_votes() {
        let mut pending: HashMap<Vec<u8>, PendingDhtQuery> = HashMap::new();
        let legit_addr: SocketAddr = "93.184.216.10:6881".parse().unwrap();
        let spoof_addr: SocketAddr = "198.51.100.99:6881".parse().unwrap();
        let now = Instant::now();
        pending.insert(
            b"tx1".to_vec(),
            PendingDhtQuery {
                target_addr: legit_addr,
                info_hash: None,
                info_hash_hex: None,
                created_at: now,
            },
        );
        let mut routing = DhtRoutingTable::new(MAX_ROUTING_NODES);
        let mut votes = HashMap::new();
        let mut bound_ip = None;
        let orig_node_id = [0x11u8; 20];
        let mut node_id = orig_node_id;
        let opts = DhtOptions {
            ssrf_mitigation: true,
            enable_bep42: true,
            ..Default::default()
        };
        let tel = BtTelemetryCounters::default();
        let attacker_node = CompactNode {
            id: bep42_generate_node_id(IpAddr::V4(Ipv4Addr::new(93, 184, 217, 5))),
            addr: "93.184.217.5:6881".parse().unwrap(),
        };

        // 1. Completely unsolicited tx_id -> rejected; routing and ext_ip_votes untouched.
        let unsolicited = KrpcParsedResponse {
            tx_id: b"evil".to_vec(),
            nodes: vec![attacker_node],
            peers: Vec::new(),
            external_ip: Some(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8))),
        };
        assert!(apply_verified_krpc_response(
            unsolicited,
            spoof_addr,
            now,
            &mut pending,
            &mut routing,
            &mut votes,
            &mut bound_ip,
            &mut node_id,
            &opts,
            &tel,
        )
        .is_none());
        assert_eq!(routing.len(), 0);
        assert!(votes.is_empty());
        assert_eq!(node_id, orig_node_id);

        // 2. Spoofed source IP with a real pending tx_id -> rejected AND does NOT drop pending!
        let spoofed = KrpcParsedResponse {
            tx_id: b"tx1".to_vec(),
            nodes: vec![attacker_node],
            peers: Vec::new(),
            external_ip: Some(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8))),
        };
        assert!(apply_verified_krpc_response(
            spoofed,
            spoof_addr,
            now,
            &mut pending,
            &mut routing,
            &mut votes,
            &mut bound_ip,
            &mut node_id,
            &opts,
            &tel,
        )
        .is_none());
        assert_eq!(routing.len(), 0);
        assert!(votes.is_empty());
        assert!(pending.contains_key(b"tx1".as_slice()));

        // 3. Matching tx_id + matching source IP -> accepted!
        let legit = KrpcParsedResponse {
            tx_id: b"tx1".to_vec(),
            nodes: vec![attacker_node],
            peers: Vec::new(),
            external_ip: Some(IpAddr::V4(Ipv4Addr::new(1, 2, 3, 4))),
        };
        assert!(apply_verified_krpc_response(
            legit,
            legit_addr,
            now,
            &mut pending,
            &mut routing,
            &mut votes,
            &mut bound_ip,
            &mut node_id,
            &opts,
            &tel,
        )
        .is_some());
        assert_eq!(routing.len(), 1);
        assert_eq!(votes.len(), 1);
        assert!(!pending.contains_key(b"tx1".as_slice()));
    }

    #[test]
    fn routing_table_evicts_dead_and_lru_nodes_at_512_cap() {
        let mut table = DhtRoutingTable::new(MAX_ROUTING_NODES);
        let t0 = Instant::now();
        for i in 0..MAX_ROUTING_NODES {
            let b1 = ((i >> 8) & 0xFF) as u8;
            let b2 = (i & 0xFF) as u8;
            let ip = Ipv4Addr::new(11 + (b1 % 100), b2, ((i * 7) & 0xFF) as u8, 1);
            let node = CompactNode {
                id: [b2; 20],
                addr: SocketAddr::new(IpAddr::V4(ip), 6881),
            };
            assert!(table.insert_or_replace(node, t0 + Duration::from_millis(i as u64)));
        }
        assert_eq!(table.len(), MAX_ROUTING_NODES);

        // Mark node #100 as timed out (dead) -> it must be evicted first on new insert.
        let dead_addr = SocketAddr::new(
            IpAddr::V4(Ipv4Addr::new(11, 100, ((100 * 7) & 0xFF) as u8, 1)),
            6881,
        );
        table.mark_timeout(dead_addr);
        let fresh1 = CompactNode {
            id: [0xEE; 20],
            addr: "198.51.100.77:6881".parse().unwrap(),
        };
        assert!(table.insert_or_replace(fresh1, t0 + Duration::from_secs(60)));
        assert_eq!(table.len(), MAX_ROUTING_NODES);
        assert!(!table.contains(&dead_addr));
        assert!(table.contains(&fresh1.addr));

        // With no dead nodes left, oldest `last_seen` (node #0 at t0) is evicted via LRU.
        let oldest_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(11, 0, 0, 1)), 6881);
        let fresh2 = CompactNode {
            id: [0xDD; 20],
            addr: "203.0.113.88:6881".parse().unwrap(),
        };
        assert!(table.insert_or_replace(fresh2, t0 + Duration::from_secs(120)));
        assert_eq!(table.len(), MAX_ROUTING_NODES);
        assert!(!table.contains(&oldest_addr));
        assert!(table.contains(&fresh2.addr));
    }

    #[test]
    fn dht_rate_limiter_actuates_dht_upload_rate_limit_bps_dynamically() {
        let dials = Arc::new(BtTuningDials::default());
        dials
            .dht_upload_rate_limit_bps
            .store(20_000, Ordering::Relaxed);
        let mut limiter = DhtRateLimiter::with_dials(20_000, Some(Arc::clone(&dials)));
        let t0 = limiter.last;
        // Initial burst = 10,000 B -> 5,000 B succeeds immediately.
        assert!(limiter.try_consume(5_000, t0));

        // Dynamically shrink dial to 2,048 B/s -> max_burst clamps to 1,024 B immediately.
        dials
            .dht_upload_rate_limit_bps
            .store(2_048, Ordering::Relaxed);
        assert!(
            !limiter.try_consume(1_500, t0),
            "shrinking dht_upload_rate_limit_bps must immediately bound burst"
        );
        assert!(limiter.try_consume(1_024, t0));
        assert!(!limiter.try_consume(100, t0));

        // Setting dial to 0 disables rate limiting immediately.
        dials.dht_upload_rate_limit_bps.store(0, Ordering::Relaxed);
        assert!(limiter.try_consume(50_000, t0));
    }
}
