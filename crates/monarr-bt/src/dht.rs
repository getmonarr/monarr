use crate::bencode::{decode, BencodeValue};
use crate::dials::BtTuningDials;
use crate::swarm::TorrentRuntimeEntry;
use crate::telemetry::BtTelemetryCounters;
use monarr_core::{MonarrError, Result, TransferState};
use rand::Rng;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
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

struct DhtRateLimiter {
    rate_bps: f64,
    max_burst: f64,
    tokens: f64,
    last: Instant,
}

impl DhtRateLimiter {
    fn new(rate_bps: u64) -> Self {
        let rate = rate_bps as f64;
        let max_burst = if rate_bps == 0 {
            0.0
        } else {
            (rate * 0.5).max(1024.0)
        };
        Self {
            rate_bps: rate,
            max_burst,
            tokens: max_burst,
            last: Instant::now(),
        }
    }

    fn try_consume(&mut self, bytes: usize, now: Instant) -> bool {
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
    info_hash: Option<[u8; 20]>,
    info_hash_hex: Option<String>,
    created_at: Instant,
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
    routing: &HashMap<SocketAddr, CompactNode>,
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
) -> Result<()> {
    if strict_private_mode.load(Ordering::SeqCst) || cancel.is_cancelled() {
        dht_socket_running.store(false, Ordering::SeqCst);
        return Ok(());
    }
    let std_sock = std::net::UdpSocket::bind("0.0.0.0:0")
        .map_err(|e| MonarrError::Network(format!("failed to bind public DHT UDP socket: {e}")))?;
    std_sock
        .set_nonblocking(true)
        .map_err(|e| MonarrError::Network(format!("failed to set DHT socket nonblocking: {e}")))?;
    let sock = UdpSocket::from_std(std_sock).map_err(|e| {
        MonarrError::Network(format!("failed to register DHT socket with tokio: {e}"))
    })?;
    dht_socket_running.store(true, Ordering::SeqCst);
    let guard = DhtRunningGuard(Arc::clone(&dht_socket_running));
    let node_id = random_node_id();

    tokio::spawn(async move {
        let _guard = guard;
        let mut bootstrap_addrs: Vec<SocketAddr> = Vec::new();
        let mut routing: HashMap<SocketAddr, CompactNode> = HashMap::new();
        let mut pending: HashMap<Vec<u8>, PendingDhtQuery> = HashMap::new();
        let mut lookups: HashMap<[u8; 20], ActiveLookup> = HashMap::new();
        let mut last_lookup_at: HashMap<[u8; 20], Instant> = HashMap::new();
        let mut tx_seq: u32 = 1;
        let mut bootstrap_sent: usize = 0;
        let mut rate_limiter = DhtRateLimiter::new(dht_upload_rate_limit_bps);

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
                    if let Ok((n, _from)) = recv {
                        if let Ok(Some(resp)) = parse_krpc_response(&buf[..n]) {
                            let pq = pending.remove(&resp.tx_id);
                            if !resp.nodes.is_empty() {
                                for node in &resp.nodes {
                                    if routing.len() < MAX_ROUTING_NODES {
                                        routing.entry(node.addr).or_insert(*node);
                                    }
                                }
                            }
                            if let Some(PendingDhtQuery { info_hash: Some(ih), info_hash_hex: Some(hash), .. }) = pq {
                                if !resp.peers.is_empty() {
                                    let entry_opt = entries.read().await.get(&hash).cloned();
                                    if let Some(entry) = entry_opt {
                                        let policy = entry.policy();
                                        if policy.dht_enabled
                                            && !policy.is_private
                                            && !strict_private_mode.load(Ordering::SeqCst)
                                        {
                                            let interleave_k = dials
                                                .dht_interleave_front_k
                                                .load(Ordering::Relaxed)
                                                as usize;
                                            let added = entry.merge_dht_candidates(
                                                &resp.peers,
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
                                        if !resp.nodes.is_empty() {
                                            for node in &resp.nodes {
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
                    pending.retain(|_, v| now.saturating_duration_since(v.created_at) < Duration::from_secs(30));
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
}
