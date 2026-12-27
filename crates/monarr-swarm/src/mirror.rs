//! Keyless stateless mirror HTTP server and verifying [`MirrorClient`].
//!
//! Security boundary:
//! - Holds **zero** signing keys, **zero** `SwarmEpochPSK`, and **zero** CAPMail credentials.
//! - Relays **zero** media bytes (only bounded signed manifests, content-addressed `.torrent`
//!   files, ephemeral peer lists, and `3s` simultaneous uTP hole-punch rendezvous signals).
//! - [`MirrorClient`] verifies every signature, Merkle root, `log_seq` monotonicity, and
//!   `SHA256(raw_info)` client-side so a compromised mirror has zero forgery power.

use crate::catalog::{
    compute_delta_page_merkle_hex, verify_delta_page, verify_torrent_for_manifest,
    CatalogDeltaPage, ReleaseManifest, ReleaseManifestPayload, ReleaseTombstone, MAX_DELTA_LIMIT,
    MAX_TORRENT_FETCH_BYTES,
};
use async_trait::async_trait;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path as AxumPath, Query, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::Utc;
use monarr_bt::swarm_noise::UtpPunchSignal;
use monarr_bt::utp_punch::validate_punch_peer_addr;
use monarr_core::net::IpScopePolicy;
use monarr_core::{MonarrError, Result};
use monarr_metainfo::bencode::decode_with_raw_info;
use monarr_metainfo::metainfo::TorrentMetainfo;
use monarr_swarm_crypto::validate_hex32;
use serde::{Deserialize, Serialize};
use sha2::{Digest as Sha2Digest, Sha256};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::oneshot;

/// Maximum JSON request body accepted by rendezvous endpoints (`4 KiB`).
pub const MAX_RENDEZVOUS_BODY_BYTES: usize = 4 * 1024;
/// Maximum JSON response body accepted by [`MirrorClient::fetch_delta`] (`8 MiB`).
pub const MAX_DELTA_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
/// Default simultaneous uTP hole-punch matching window (`3s`).
pub const DEFAULT_PUNCH_MATCH_WINDOW: Duration = Duration::from_secs(3);
/// Hard upper bound on retained completed punch replay tokens alongside the 60s TTL GC.
pub const MAX_PUNCH_TOKENS: usize = 4_096;

/// Bounded configuration for the keyless stateless mirror.
#[derive(Debug, Clone)]
pub struct MirrorConfig {
    pub swarm_id: [u8; 32],
    pub max_delta_limit: usize,
    pub max_torrent_bytes: usize,
    pub announce_ttl: Duration,
    pub max_announce_torrents: usize,
    pub max_peers_per_torrent: usize,
    pub punch_match_window: Duration,
    pub punch_max_pending: usize,
    pub punch_rate_limit_per_peer_per_min: usize,
    pub punch_signal_max_age_secs: i64,
    pub punch_max_clock_skew_secs: i64,
    pub ip_scope: IpScopePolicy,
}

impl MirrorConfig {
    pub fn strict(swarm_id: [u8; 32]) -> Self {
        Self {
            swarm_id,
            max_delta_limit: MAX_DELTA_LIMIT,
            max_torrent_bytes: MAX_TORRENT_FETCH_BYTES,
            announce_ttl: Duration::from_secs(300),
            max_announce_torrents: 1024,
            max_peers_per_torrent: 64,
            punch_match_window: DEFAULT_PUNCH_MATCH_WINDOW,
            punch_max_pending: 256,
            punch_rate_limit_per_peer_per_min: 8,
            punch_signal_max_age_secs: 30,
            punch_max_clock_skew_secs: 10,
            ip_scope: IpScopePolicy::PublicOnly,
        }
    }
}

/// Read-only storage interface exposing ONLY signed catalog records and `.torrent` bytes.
#[async_trait]
pub trait MirrorCatalogSource: Send + Sync {
    async fn catalog_delta(&self, from_seq: u64, limit: usize) -> Result<CatalogDeltaPage>;
    async fn torrent_bytes(&self, raw_info_sha256: &str) -> Result<Option<Vec<u8>>>;
}

/// Simple keyless in-memory store holding signed manifests, signed tombstones, and `.torrent` blobs.
#[derive(Default)]
pub struct InMemoryMirrorStore {
    inner: Mutex<MirrorStoreInner>,
}

#[derive(Default)]
struct MirrorStoreInner {
    manifests: BTreeMap<u64, ReleaseManifest>,
    tombstones: BTreeMap<u64, ReleaseTombstone>,
    torrents: HashMap<String, Vec<u8>>,
}

impl InMemoryMirrorStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert_manifest(&self, manifest: ReleaseManifest) {
        let seq = manifest.payload().log_seq;
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.manifests.insert(seq, manifest);
    }

    pub fn insert_tombstone(&self, tombstone: ReleaseTombstone) {
        let seq = tombstone.payload().log_seq;
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.tombstones.insert(seq, tombstone);
    }

    /// Store raw `.torrent` bytes under `raw_info_sha256` (tests can also seed tampered bytes).
    pub fn insert_torrent_raw(&self, raw_info_sha256: impl Into<String>, bytes: Vec<u8>) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.torrents.insert(raw_info_sha256.into(), bytes);
    }
}

#[async_trait]
impl MirrorCatalogSource for InMemoryMirrorStore {
    async fn catalog_delta(&self, from_seq: u64, limit: usize) -> Result<CatalogDeltaPage> {
        let cap = limit.clamp(1, MAX_DELTA_LIMIT);
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut seqs: Vec<(u64, bool)> = g
            .manifests
            .range((from_seq.saturating_add(1))..)
            .map(|(s, _)| (*s, true))
            .chain(
                g.tombstones
                    .range((from_seq.saturating_add(1))..)
                    .map(|(s, _)| (*s, false)),
            )
            .collect();
        seqs.sort_by_key(|(s, _)| *s);
        seqs.truncate(cap);
        let mut manifests = Vec::new();
        let mut tombstones = Vec::new();
        let mut to_seq = from_seq;
        for (seq, is_manifest) in seqs {
            to_seq = seq;
            if is_manifest {
                if let Some(m) = g.manifests.get(&seq) {
                    manifests.push(m.clone());
                }
            } else if let Some(t) = g.tombstones.get(&seq) {
                tombstones.push(t.clone());
            }
        }
        let merkle_head_hex = compute_delta_page_merkle_hex(&manifests, &tombstones)?;
        Ok(CatalogDeltaPage {
            from_seq,
            to_seq,
            merkle_head_hex,
            manifests,
            tombstones,
        })
    }

    async fn torrent_bytes(&self, raw_info_sha256: &str) -> Result<Option<Vec<u8>>> {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Ok(g.torrents.get(raw_info_sha256).cloned())
    }
}

#[derive(Clone)]
struct CachedPeer {
    peer_addr: SocketAddr,
    expires_at: Instant,
}

struct PendingPunchEntry {
    info_hash_v1: String,
    first_pubkey: [u8; 32],
    first_addr: SocketAddr,
    first_signal: UtpPunchSignal,
    responder: oneshot::Sender<RendezvousPunchResponse>,
    expires_at: Instant,
}

#[derive(Default)]
struct RendezvousState {
    peers: HashMap<String, HashMap<String, CachedPeer>>,
    pending_punches: HashMap<String, PendingPunchEntry>,
    used_punch_tokens: HashMap<String, Instant>,
    used_punch_order: VecDeque<(String, Instant)>,
    peer_punch_rates: HashMap<[u8; 32], VecDeque<Instant>>,
}

impl RendezvousState {
    fn gc(&mut self, now: Instant) {
        self.peers.retain(|_, map| {
            map.retain(|_, entry| entry.expires_at > now);
            !map.is_empty()
        });
        self.pending_punches
            .retain(|_, entry| entry.expires_at > now);
        self.used_punch_tokens.retain(|_, exp| *exp > now);
        while let Some((_, exp)) = self.used_punch_order.front() {
            if *exp <= now {
                self.used_punch_order.pop_front();
            } else {
                break;
            }
        }
        let window = Duration::from_secs(60);
        self.peer_punch_rates.retain(|_, q| {
            while let Some(&front) = q.front() {
                if now.saturating_duration_since(front) > window {
                    q.pop_front();
                } else {
                    break;
                }
            }
            !q.is_empty()
        });
    }

    fn record_used_punch_token(&mut self, token: String, expires_at: Instant) {
        if self.used_punch_tokens.contains_key(&token) {
            return;
        }
        while self.used_punch_tokens.len() >= MAX_PUNCH_TOKENS {
            let Some((oldest_tok, oldest_exp)) = self.used_punch_order.pop_front() else {
                self.used_punch_tokens.clear();
                break;
            };
            if self.used_punch_tokens.get(&oldest_tok) == Some(&oldest_exp) {
                self.used_punch_tokens.remove(&oldest_tok);
            }
        }
        self.used_punch_tokens.insert(token.clone(), expires_at);
        self.used_punch_order.push_back((token, expires_at));
    }
}

/// Stateless keyless mirror server state.
///
/// Structurally incapable of signing or decrypting swarm traffic: contains zero keys,
/// zero `SwarmEpochPSK`, and zero CAPMail credentials.
#[derive(Clone)]
pub struct MirrorState {
    pub cfg: MirrorConfig,
    source: Arc<dyn MirrorCatalogSource>,
    rendezvous: Arc<Mutex<RendezvousState>>,
}

impl MirrorState {
    pub fn new(cfg: MirrorConfig, source: Arc<dyn MirrorCatalogSource>) -> Self {
        let mut bounded_cfg = cfg;
        bounded_cfg.max_delta_limit = bounded_cfg.max_delta_limit.clamp(1, MAX_DELTA_LIMIT);
        bounded_cfg.max_torrent_bytes = bounded_cfg
            .max_torrent_bytes
            .clamp(1, MAX_TORRENT_FETCH_BYTES);
        Self {
            cfg: bounded_cfg,
            source,
            rendezvous: Arc::new(Mutex::new(RendezvousState::default())),
        }
    }

    pub fn swarm_id_hex(&self) -> String {
        hex::encode(self.cfg.swarm_id)
    }
}

/// Build the keyless stateless mirror `axum::Router`.
pub fn mirror_router(state: MirrorState) -> Router {
    Router::new()
        .route("/swarm/v1/catalog/delta", get(handle_catalog_delta))
        .route(
            "/swarm/v1/torrents/{raw_info_sha256}",
            get(handle_get_torrent),
        )
        .route(
            "/swarm/v1/rendezvous/announce",
            post(handle_rendezvous_announce)
                .layer(DefaultBodyLimit::max(MAX_RENDEZVOUS_BODY_BYTES)),
        )
        .route(
            "/swarm/v1/rendezvous/punch",
            post(handle_rendezvous_punch).layer(DefaultBodyLimit::max(MAX_RENDEZVOUS_BODY_BYTES)),
        )
        .with_state(state)
}

#[derive(Debug, Deserialize)]
struct DeltaQuery {
    #[serde(default)]
    from_seq: u64,
    limit: Option<usize>,
}

async fn handle_catalog_delta(
    State(st): State<MirrorState>,
    Query(q): Query<DeltaQuery>,
) -> Response {
    let limit = q.limit.unwrap_or(100);
    if limit == 0 || limit > st.cfg.max_delta_limit {
        return json_err(
            StatusCode::BAD_REQUEST,
            format!("limit must be in 1..={}", st.cfg.max_delta_limit),
        );
    }
    match st.source.catalog_delta(q.from_seq, limit).await {
        Ok(page) => {
            if page.manifests.len().saturating_add(page.tombstones.len()) > st.cfg.max_delta_limit {
                return json_err(
                    StatusCode::BAD_GATEWAY,
                    "mirror source exceeded delta limit",
                );
            }
            Json(page).into_response()
        }
        Err(e) => json_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn handle_get_torrent(
    State(st): State<MirrorState>,
    AxumPath(raw_sha): AxumPath<String>,
) -> Response {
    if validate_hex32(&raw_sha, "raw_info_sha256").is_err() {
        return json_err(
            StatusCode::BAD_REQUEST,
            "raw_info_sha256 must be 64 lowercase hex characters",
        );
    }
    match st.source.torrent_bytes(&raw_sha).await {
        Ok(Some(bytes)) => {
            if bytes.len() > st.cfg.max_torrent_bytes {
                return json_err(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    format!("torrent exceeds {} bytes", st.cfg.max_torrent_bytes),
                );
            }
            let mut headers = axum::http::HeaderMap::new();
            headers.insert(
                header::CONTENT_TYPE,
                "application/x-bittorrent".parse().unwrap(),
            );
            if let Ok(hv) = raw_sha.parse() {
                headers.insert("x-content-sha256", hv);
            }
            (StatusCode::OK, headers, bytes).into_response()
        }
        Ok(None) => json_err(StatusCode::NOT_FOUND, "torrent not found"),
        Err(e) => json_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

/// Ephemeral peer announce payload (zero media bytes relayed).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RendezvousAnnounceRequest {
    pub swarm_id_hex: String,
    pub info_hash_v1: String,
    pub peer_id: String,
    pub peer_addr: SocketAddr,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RendezvousAnnounceResponse {
    pub peers: Vec<SocketAddr>,
    pub ttl_secs: u64,
    pub media_bytes_relayed: u64,
}

async fn handle_rendezvous_announce(State(st): State<MirrorState>, body: Bytes) -> Response {
    if body.len() > MAX_RENDEZVOUS_BODY_BYTES {
        return json_err(StatusCode::PAYLOAD_TOO_LARGE, "announce payload too large");
    }
    let req: RendezvousAnnounceRequest = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => {
            return json_err(
                StatusCode::BAD_REQUEST,
                format!("invalid announce JSON: {e}"),
            )
        }
    };
    if !ct_eq_str(&req.swarm_id_hex, &st.swarm_id_hex()) {
        return json_err(StatusCode::BAD_REQUEST, "swarm_id_hex mismatch");
    }
    if !is_lower_hex_len(&req.info_hash_v1, 40) {
        return json_err(
            StatusCode::BAD_REQUEST,
            "info_hash_v1 must be 40 lowercase hex characters",
        );
    }
    if !is_safe_token(&req.peer_id, 64) {
        return json_err(StatusCode::BAD_REQUEST, "invalid peer_id");
    }
    let validated_addr = match validate_punch_peer_addr(req.peer_addr, st.cfg.ip_scope) {
        Ok(a) => a,
        Err(e) => return json_err(StatusCode::BAD_REQUEST, e.to_string()),
    };

    let now = Instant::now();
    let exp = now + st.cfg.announce_ttl;
    let peers: Vec<SocketAddr> = {
        let mut g = st.rendezvous.lock().unwrap_or_else(|e| e.into_inner());
        g.gc(now);
        if !g.peers.contains_key(&req.info_hash_v1) && g.peers.len() >= st.cfg.max_announce_torrents
        {
            return json_err(StatusCode::TOO_MANY_REQUESTS, "mirror announce table full");
        }
        let table = g.peers.entry(req.info_hash_v1.clone()).or_default();
        if !table.contains_key(&req.peer_id) && table.len() >= st.cfg.max_peers_per_torrent {
            return json_err(StatusCode::TOO_MANY_REQUESTS, "torrent peer list full");
        }
        table.insert(
            req.peer_id.clone(),
            CachedPeer {
                peer_addr: validated_addr,
                expires_at: exp,
            },
        );
        table
            .iter()
            .filter(|(pid, _)| *pid != &req.peer_id)
            .map(|(_, entry)| entry.peer_addr)
            .collect()
    };

    Json(RendezvousAnnounceResponse {
        peers,
        ttl_secs: st.cfg.announce_ttl.as_secs(),
        media_bytes_relayed: 0,
    })
    .into_response()
}

/// Simultaneous uTP hole-punch rendezvous request carrying a signed `0x85 UtpPunchSignal`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RendezvousPunchRequest {
    pub pair_token: String,
    pub info_hash_v1: String,
    pub signal: UtpPunchSignal,
}

/// Response brokering two cone-NAT peers without relaying a single media byte.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RendezvousPunchResponse {
    pub matched: bool,
    pub pair_token: String,
    pub peer_addr: Option<SocketAddr>,
    pub peer_signal: Option<UtpPunchSignal>,
    pub execute_within_ms: u64,
    pub media_bytes_relayed: u64,
}

async fn handle_rendezvous_punch(State(st): State<MirrorState>, body: Bytes) -> Response {
    if body.len() > MAX_RENDEZVOUS_BODY_BYTES {
        return json_err(StatusCode::PAYLOAD_TOO_LARGE, "punch payload too large");
    }
    let req: RendezvousPunchRequest = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => return json_err(StatusCode::BAD_REQUEST, format!("invalid punch JSON: {e}")),
    };
    if !is_safe_token(&req.pair_token, 128) {
        return json_err(StatusCode::BAD_REQUEST, "invalid pair_token");
    }
    if !is_lower_hex_len(&req.info_hash_v1, 40) {
        return json_err(
            StatusCode::BAD_REQUEST,
            "info_hash_v1 must be 40 lowercase hex characters",
        );
    }
    if req.signal.swarm_id != st.cfg.swarm_id {
        return json_err(StatusCode::BAD_REQUEST, "punch signal swarm_id mismatch");
    }
    if req.signal.token != req.pair_token {
        return json_err(
            StatusCode::BAD_REQUEST,
            "punch signal token must match pair_token",
        );
    }
    let now_unix = Utc::now().timestamp();
    let age = now_unix.saturating_sub(req.signal.issue_unix_secs);
    if age > st.cfg.punch_signal_max_age_secs || age < -st.cfg.punch_max_clock_skew_secs {
        return json_err(
            StatusCode::BAD_REQUEST,
            "punch signal outside freshness window",
        );
    }
    if let Err(e) = req.signal.verify_signature(&req.signal.signer_pubkey) {
        return json_err(StatusCode::BAD_REQUEST, e.to_string());
    }
    let validated_addr = match validate_punch_peer_addr(req.signal.peer_addr, st.cfg.ip_scope) {
        Ok(a) => a,
        Err(e) => return json_err(StatusCode::BAD_REQUEST, e.to_string()),
    };

    let now = Instant::now();
    enum SlotAction {
        Matched(Box<RendezvousPunchResponse>),
        Wait(oneshot::Receiver<RendezvousPunchResponse>),
        Rejected(StatusCode, &'static str),
    }

    let action = {
        let mut g = st.rendezvous.lock().unwrap_or_else(|e| e.into_inner());
        g.gc(now);

        if g.used_punch_tokens.contains_key(&req.pair_token) {
            SlotAction::Rejected(StatusCode::CONFLICT, "pair_token already completed")
        } else {
            let rate_limited = g
                .peer_punch_rates
                .get(&req.signal.signer_pubkey)
                .is_some_and(|q| q.len() >= st.cfg.punch_rate_limit_per_peer_per_min);
            if rate_limited {
                SlotAction::Rejected(StatusCode::TOO_MANY_REQUESTS, "punch rate limit exceeded")
            } else if let Some(first) = g.pending_punches.remove(&req.pair_token) {
                if first.info_hash_v1 != req.info_hash_v1 {
                    g.pending_punches.insert(req.pair_token.clone(), first);
                    SlotAction::Rejected(StatusCode::BAD_REQUEST, "pair_token info_hash mismatch")
                } else if first.first_pubkey == req.signal.signer_pubkey {
                    g.pending_punches.insert(req.pair_token.clone(), first);
                    SlotAction::Rejected(StatusCode::BAD_REQUEST, "cannot punch with self")
                } else {
                    g.peer_punch_rates
                        .entry(req.signal.signer_pubkey)
                        .or_default()
                        .push_back(now);
                    g.record_used_punch_token(
                        req.pair_token.clone(),
                        now + Duration::from_secs(60),
                    );
                    let exec_ms = st.cfg.punch_match_window.as_millis() as u64;
                    let for_first = RendezvousPunchResponse {
                        matched: true,
                        pair_token: req.pair_token.clone(),
                        peer_addr: Some(validated_addr),
                        peer_signal: Some(req.signal.clone()),
                        execute_within_ms: exec_ms,
                        media_bytes_relayed: 0,
                    };
                    let for_second = RendezvousPunchResponse {
                        matched: true,
                        pair_token: req.pair_token.clone(),
                        peer_addr: Some(first.first_addr),
                        peer_signal: Some(first.first_signal),
                        execute_within_ms: exec_ms,
                        media_bytes_relayed: 0,
                    };
                    let _ = first.responder.send(for_first);
                    SlotAction::Matched(Box::new(for_second))
                }
            } else if g.pending_punches.len() >= st.cfg.punch_max_pending {
                SlotAction::Rejected(StatusCode::TOO_MANY_REQUESTS, "mirror punch queue full")
            } else {
                g.peer_punch_rates
                    .entry(req.signal.signer_pubkey)
                    .or_default()
                    .push_back(now);
                let (tx, rx) = oneshot::channel();
                g.pending_punches.insert(
                    req.pair_token.clone(),
                    PendingPunchEntry {
                        info_hash_v1: req.info_hash_v1.clone(),
                        first_pubkey: req.signal.signer_pubkey,
                        first_addr: validated_addr,
                        first_signal: req.signal.clone(),
                        responder: tx,
                        expires_at: now + st.cfg.punch_match_window,
                    },
                );
                SlotAction::Wait(rx)
            }
        }
    };

    match action {
        SlotAction::Rejected(status, msg) => json_err(status, msg),
        SlotAction::Matched(resp) => Json(*resp).into_response(),
        SlotAction::Wait(rx) => match tokio::time::timeout(st.cfg.punch_match_window, rx).await {
            Ok(Ok(resp)) => Json(resp).into_response(),
            _ => {
                let mut g = st.rendezvous.lock().unwrap_or_else(|e| e.into_inner());
                g.pending_punches.remove(&req.pair_token);
                (
                    StatusCode::REQUEST_TIMEOUT,
                    Json(RendezvousPunchResponse {
                        matched: false,
                        pair_token: req.pair_token,
                        peer_addr: None,
                        peer_signal: None,
                        execute_within_ms: 0,
                        media_bytes_relayed: 0,
                    }),
                )
                    .into_response()
            }
        },
    }
}

/// Member-side verifying client for untrusted keyless mirrors.
///
/// Rejects forged manifests, out-of-order `log_seq`, invalid Merkle roots, non-`private=1`,
/// BTN/PTP `info.source`, and tampered `.torrent` payloads unconditionally.
#[derive(Clone)]
pub struct MirrorClient {
    base_url: url::Url,
    http: reqwest::Client,
    swarm_id_hex: String,
}

impl MirrorClient {
    pub fn new(base_url: &str, swarm_id: [u8; 32]) -> Result<Self> {
        let parsed = url::Url::parse(base_url.trim())
            .map_err(|e| MonarrError::Config(format!("invalid mirror URL: {e}")))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(MonarrError::Policy(
                "mirror URL must use http:// or https://".into(),
            ));
        }
        if !parsed.username().is_empty() || parsed.password().is_some() {
            return Err(MonarrError::Policy(
                "mirror URL must not embed credentials".into(),
            ));
        }
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(10))
            .build()
            .map_err(|e| MonarrError::Internal(format!("mirror HTTP client build: {e}")))?;
        Ok(Self {
            base_url: parsed,
            http,
            swarm_id_hex: hex::encode(swarm_id),
        })
    }

    fn endpoint(&self, path: &str) -> Result<url::Url> {
        self.base_url
            .join(path)
            .map_err(|e| MonarrError::Config(format!("mirror endpoint join: {e}")))
    }

    /// Fetch and cryptographically verify a delta page from the untrusted mirror.
    pub async fn fetch_delta<F>(
        &self,
        from_seq: u64,
        limit: usize,
        resolve_trusted_key: F,
    ) -> Result<CatalogDeltaPage>
    where
        F: FnMut(&str) -> Option<[u8; 32]>,
    {
        if limit == 0 || limit > MAX_DELTA_LIMIT {
            return Err(MonarrError::Policy(format!(
                "delta limit must be in 1..={MAX_DELTA_LIMIT}"
            )));
        }
        let mut url = self.endpoint("/swarm/v1/catalog/delta")?;
        url.query_pairs_mut()
            .append_pair("from_seq", &from_seq.to_string())
            .append_pair("limit", &limit.to_string());
        let resp = self
            .http
            .get(url)
            .send()
            .await
            .map_err(|e| MonarrError::Network(format!("mirror delta fetch: {e}")))?;
        if !resp.status().is_success() {
            return Err(MonarrError::Network(format!(
                "mirror delta HTTP {}",
                resp.status().as_u16()
            )));
        }
        let body = read_bounded_bytes(resp, MAX_DELTA_RESPONSE_BYTES).await?;
        let page: CatalogDeltaPage = serde_json::from_slice(&body)
            .map_err(|e| MonarrError::Parse(format!("invalid mirror delta JSON: {e}")))?;
        verify_delta_page(&page, from_seq, &self.swarm_id_hex, resolve_trusted_key)?;
        Ok(page)
    }

    /// Fetch a `.torrent` blob by `raw_info_sha256` and strictly verify against `manifest`.
    pub async fn fetch_verified_torrent(
        &self,
        manifest: &ReleaseManifestPayload,
    ) -> Result<(Vec<u8>, TorrentMetainfo)> {
        manifest.validate()?;
        let url = self.endpoint(&format!("/swarm/v1/torrents/{}", manifest.raw_info_sha256))?;
        let resp = self
            .http
            .get(url)
            .send()
            .await
            .map_err(|e| MonarrError::Network(format!("mirror torrent fetch: {e}")))?;
        if !resp.status().is_success() {
            return Err(MonarrError::Network(format!(
                "mirror torrent HTTP {}",
                resp.status().as_u16()
            )));
        }
        let bytes = read_bounded_bytes(resp, MAX_TORRENT_FETCH_BYTES).await?;
        let meta = verify_torrent_for_manifest(manifest, &bytes)?;
        // Double-check raw_info hash independently for audit clarity.
        let (_, raw_info_opt) = decode_with_raw_info(&bytes)?;
        let raw_info = raw_info_opt.ok_or_else(|| MonarrError::Parse("missing raw_info".into()))?;
        let digest_hex = hex::encode(Sha256::digest(raw_info));
        if !ct_eq_str(&digest_hex, &manifest.raw_info_sha256) {
            return Err(MonarrError::Policy(
                "mirror returned tampered torrent".into(),
            ));
        }
        Ok((bytes, meta))
    }

    /// Announce ephemeral presence to the mirror (zero media bytes relayed).
    pub async fn announce(
        &self,
        req: &RendezvousAnnounceRequest,
    ) -> Result<RendezvousAnnounceResponse> {
        let url = self.endpoint("/swarm/v1/rendezvous/announce")?;
        let resp = self
            .http
            .post(url)
            .json(req)
            .send()
            .await
            .map_err(|e| MonarrError::Network(format!("mirror announce: {e}")))?;
        if !resp.status().is_success() {
            return Err(MonarrError::Network(format!(
                "mirror announce HTTP {}",
                resp.status().as_u16()
            )));
        }
        let body = read_bounded_bytes(resp, 64 * 1024).await?;
        serde_json::from_slice(&body)
            .map_err(|e| MonarrError::Parse(format!("invalid announce response: {e}")))
    }

    /// Request a simultaneous `3s` uTP hole-punch rendezvous match.
    pub async fn request_punch(
        &self,
        req: &RendezvousPunchRequest,
    ) -> Result<RendezvousPunchResponse> {
        let url = self.endpoint("/swarm/v1/rendezvous/punch")?;
        let resp = self
            .http
            .post(url)
            .json(req)
            .send()
            .await
            .map_err(|e| MonarrError::Network(format!("mirror punch: {e}")))?;
        if !resp.status().is_success() {
            return Err(MonarrError::Network(format!(
                "mirror punch HTTP {}",
                resp.status().as_u16()
            )));
        }
        let body = read_bounded_bytes(resp, 64 * 1024).await?;
        serde_json::from_slice(&body)
            .map_err(|e| MonarrError::Parse(format!("invalid punch response: {e}")))
    }
}

async fn read_bounded_bytes(mut resp: reqwest::Response, max_bytes: usize) -> Result<Vec<u8>> {
    if let Some(len) = resp.content_length() {
        if len > max_bytes as u64 {
            return Err(MonarrError::Policy(format!(
                "mirror response exceeds {max_bytes} bytes"
            )));
        }
    }
    let mut out = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| MonarrError::Network(format!("mirror stream read: {e}")))?
    {
        if out.len().saturating_add(chunk.len()) > max_bytes {
            return Err(MonarrError::Policy(format!(
                "mirror response exceeded {max_bytes} bytes"
            )));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

fn json_err(status: StatusCode, msg: impl Into<String>) -> Response {
    (status, Json(serde_json::json!({ "error": msg.into() }))).into_response()
}

fn is_lower_hex_len(raw: &str, expected: usize) -> bool {
    raw.len() == expected
        && raw
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn is_safe_token(raw: &str, max_len: usize) -> bool {
    !raw.is_empty()
        && raw.len() <= max_len
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn ct_eq_str(a: &str, b: &str) -> bool {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    if ab.len() != bb.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in ab.iter().zip(bb.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::{
        build_test_swarm_torrent, ManifestFileEntry, ManifestMediaInfo, ReleaseManifestPayload,
    };
    use monarr_swarm_crypto::SwarmSigningKey;
    use tokio::net::TcpListener;

    async fn spawn_mirror(state: MirrorState) -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let router = mirror_router(state);
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        (format!("http://{addr}"), handle)
    }

    #[tokio::test]
    async fn mirror_client_rejects_tampered_manifest_and_torrent_and_enforces_http_bounds() {
        let swarm_id = [0x77u8; 32];
        let swarm_hex = hex::encode(swarm_id);
        let sk = SwarmSigningKey::generate().unwrap();
        let pk = sk.public_key_bytes();
        let pk_b64 = sk.public_key_b64();

        let (torrent, meta, raw_sha) =
            build_test_swarm_torrent("film.mkv", b"verified-media-bytes", "MONARR-SWARM:m1", 1);
        let payload = ReleaseManifestPayload {
            log_seq: 1,
            info_hash_v1: meta.info_hash_v1_hex.clone(),
            info_hash_v2: meta.info_hash_v2_hex.clone().unwrap(),
            raw_info_sha256: raw_sha.clone(),
            title: "Film.2026.2160p.DV-MYC".into(),
            clean_title: "Film 2026".into(),
            category: 2040,
            media_kind: "movie".into(),
            imdb_id: Some("tt1234567".into()),
            tmdb_id: Some(100),
            tvdb_id: None,
            season: None,
            episode: None,
            year: Some(2026),
            mediainfo: ManifestMediaInfo::default(),
            tags: vec![],
            total_bytes: meta.total_size,
            piece_length: meta.piece_length,
            private: 1,
            info_source: "MONARR-SWARM:m1".into(),
            files: vec![ManifestFileEntry {
                rel_path: meta.name.clone(),
                length: meta.total_size,
                pieces_root: hex::encode(meta.files[0].pieces_root.unwrap()),
            }],
            uploader_id: "member-1".into(),
            published_at: Utc::now(),
            is_freeleech: true,
            bounty_milli: 1000,
            fulfills_request_id: None,
            supersedes: None,
        };
        let manifest = ReleaseManifest::sign(&sk, &swarm_hex, payload.clone()).unwrap();

        let store = Arc::new(InMemoryMirrorStore::new());
        store.insert_manifest(manifest.clone());
        store.insert_torrent_raw(&raw_sha, torrent.clone());

        let (base, srv) = spawn_mirror(MirrorState::new(
            MirrorConfig::strict(swarm_id),
            store.clone(),
        ))
        .await;
        let client = MirrorClient::new(&base, swarm_id).unwrap();

        // Valid delta + valid torrent succeed.
        let page = client
            .fetch_delta(0, 10, |k| (k == pk_b64).then_some(pk))
            .await
            .unwrap();
        assert_eq!(page.to_seq, 1);
        let (fetched, _) = client.fetch_verified_torrent(&payload).await.unwrap();
        assert_eq!(fetched, torrent);

        // Tampered torrent on compromised mirror rejected 100%.
        let mut corrupt = torrent.clone();
        corrupt[15] ^= 0xFF;
        store.insert_torrent_raw(&raw_sha, corrupt);
        assert!(client.fetch_verified_torrent(&payload).await.is_err());

        // Tampered manifest on compromised mirror rejected 100%.
        let mut evil_manifest = manifest.clone();
        evil_manifest.envelope.payload.title = "Evil.Trojan".into();
        store.insert_manifest(evil_manifest);
        assert!(client
            .fetch_delta(0, 10, |k| (k == pk_b64).then_some(pk))
            .await
            .is_err());

        // Invalid hex & oversized limit return 400; oversized body returns 413.
        let http = reqwest::Client::new();
        let bad_hex = http
            .get(format!("{base}/swarm/v1/torrents/../../etc/passwd"))
            .send()
            .await
            .unwrap();
        assert!(matches!(
            bad_hex.status(),
            StatusCode::BAD_REQUEST | StatusCode::NOT_FOUND
        ));

        let bad_hex2 = http
            .get(format!("{base}/swarm/v1/torrents/ZZZZ"))
            .send()
            .await
            .unwrap();
        assert_eq!(bad_hex2.status(), StatusCode::BAD_REQUEST);

        let bad_lim = http
            .get(format!(
                "{base}/swarm/v1/catalog/delta?from_seq=0&limit=999"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(bad_lim.status(), StatusCode::BAD_REQUEST);

        let too_big = http
            .post(format!("{base}/swarm/v1/rendezvous/announce"))
            .header("content-type", "application/json")
            .body(vec![b'a'; MAX_RENDEZVOUS_BODY_BYTES + 10])
            .send()
            .await
            .unwrap();
        assert_eq!(too_big.status(), StatusCode::PAYLOAD_TOO_LARGE);

        srv.abort();
    }

    #[tokio::test]
    async fn mirror_brokers_two_cone_nat_peers_for_utp_punch_with_zero_media_relayed() {
        let swarm_id = [0x88u8; 32];
        let store = Arc::new(InMemoryMirrorStore::new());
        let (base, srv) =
            spawn_mirror(MirrorState::new(MirrorConfig::strict(swarm_id), store)).await;
        let client = MirrorClient::new(&base, swarm_id).unwrap();

        let peer_a_sk = SwarmSigningKey::generate().unwrap();
        let peer_b_sk = SwarmSigningKey::generate().unwrap();
        let ih = "ab".repeat(20);
        let now_unix = Utc::now().timestamp();

        // Announce both public cone-NAT peers (0 media bytes relayed).
        let ann_a = client
            .announce(&RendezvousAnnounceRequest {
                swarm_id_hex: hex::encode(swarm_id),
                info_hash_v1: ih.clone(),
                peer_id: "peer-a".into(),
                peer_addr: "8.8.8.8:45001".parse().unwrap(),
            })
            .await
            .unwrap();
        assert_eq!(ann_a.media_bytes_relayed, 0);
        assert!(ann_a.peers.is_empty());

        let ann_b = client
            .announce(&RendezvousAnnounceRequest {
                swarm_id_hex: hex::encode(swarm_id),
                info_hash_v1: ih.clone(),
                peer_id: "peer-b".into(),
                peer_addr: "1.1.1.1:45002".parse().unwrap(),
            })
            .await
            .unwrap();
        assert_eq!(ann_b.media_bytes_relayed, 0);
        assert_eq!(
            ann_b.peers,
            vec!["8.8.8.8:45001".parse::<SocketAddr>().unwrap()]
        );

        // Metadata/loopback announce rejected cleanly.
        assert!(client
            .announce(&RendezvousAnnounceRequest {
                swarm_id_hex: hex::encode(swarm_id),
                info_hash_v1: ih.clone(),
                peer_id: "evil".into(),
                peer_addr: "169.254.169.254:45003".parse().unwrap(),
            })
            .await
            .is_err());

        let sig_a = UtpPunchSignal::sign(
            swarm_id,
            "pair_001",
            "8.8.8.8:45001".parse().unwrap(),
            now_unix,
            &peer_a_sk,
        )
        .unwrap();
        let sig_b = UtpPunchSignal::sign(
            swarm_id,
            "pair_001",
            "1.1.1.1:45002".parse().unwrap(),
            now_unix,
            &peer_b_sk,
        )
        .unwrap();

        let c1 = client.clone();
        let ih1 = ih.clone();
        let t1 = tokio::spawn(async move {
            c1.request_punch(&RendezvousPunchRequest {
                pair_token: "pair_001".into(),
                info_hash_v1: ih1,
                signal: sig_a,
            })
            .await
            .unwrap()
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        let r2 = client
            .request_punch(&RendezvousPunchRequest {
                pair_token: "pair_001".into(),
                info_hash_v1: ih.clone(),
                signal: sig_b,
            })
            .await
            .unwrap();
        let r1 = t1.await.unwrap();

        assert!(r1.matched && r2.matched);
        assert_eq!(r1.peer_addr, Some("1.1.1.1:45002".parse().unwrap()));
        assert_eq!(r2.peer_addr, Some("8.8.8.8:45001".parse().unwrap()));
        assert_eq!(r1.media_bytes_relayed, 0);
        assert_eq!(r2.media_bytes_relayed, 0);

        srv.abort();
    }

    #[test]
    fn used_punch_tokens_enforces_max_bound_and_oldest_eviction() {
        let mut st = RendezvousState::default();
        let now = Instant::now();
        let expired = now - Duration::from_secs(1);

        // Expired token is pruned by gc before eviction logic triggers.
        st.record_used_punch_token("expired_0".into(), expired);
        st.gc(now);
        assert!(!st.used_punch_tokens.contains_key("expired_0"));

        let total = MAX_PUNCH_TOKENS + 5;
        for i in 0..total {
            st.record_used_punch_token(format!("tok_{i}"), now + Duration::from_secs(60));
        }
        assert_eq!(st.used_punch_tokens.len(), MAX_PUNCH_TOKENS);
        assert_eq!(st.used_punch_order.len(), MAX_PUNCH_TOKENS);
        for i in 0..5 {
            assert!(
                !st.used_punch_tokens.contains_key(&format!("tok_{i}")),
                "expected oldest token tok_{i} to be evicted"
            );
        }
        for i in 5..total {
            assert!(
                st.used_punch_tokens.contains_key(&format!("tok_{i}")),
                "expected live token tok_{i} to remain retained"
            );
        }
    }
}
