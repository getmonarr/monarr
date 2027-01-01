use crate::proxy::failover::{cooldown_secs_for_failures, FailoverState, FailoverTracker};
use crate::proxy::ingest_pipe::{pump_upstream_stream, resolve_stream_upstream, PumpEvent};
use crate::proxy::ts_sync::{TsPrebuffer, TS_PREBUFFER_MAX_CHUNKS};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use bytes::Bytes;
use chrono::{DateTime, Utc};
use futures::Stream;
use monarr_core::{EventBus, LiveTvModuleConfig, MonarrError, MonarrEvent, Result, SecretVault};
use monarr_db::livetv::{
    derive_livetv_pepper, LiveTvChannelRow, LiveTvSourceRow, LiveTvStreamProfileRow,
};
use monarr_db::Database;
use monarr_kernel::{
    HttpClientPool, MemoryPressureLevel, MemoryPressureMonitor, SharedAdmissionController,
};
use ring::hmac;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, Notify, OwnedSemaphorePermit, RwLock, Semaphore};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};
use uuid::Uuid;
use zeroize::Zeroizing;

/// Slow-client lag eviction thresholds: `> 3` lags within `10s` evicts ONLY that client.
pub const SLOW_CLIENT_LAG_THRESHOLD: usize = 3;
pub const SLOW_CLIENT_LAG_WINDOW: Duration = Duration::from_secs(10);

#[derive(Debug, Clone)]
pub struct StreamChunk {
    pub seq: u64,
    pub data: Bytes,
}

/// Monotonic per-connection nonce so late `Drop` tasks never evict a newer session reusing an ID.
static NEXT_CONN_NONCE: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClientSessionInfo {
    pub client_session_id: String,
    pub channel_id: String,
    pub channel_name: String,
    pub profile_id: String,
    pub token_id: Option<String>,
    pub client_name: String,
    pub client_ip: String,
    pub protocol: String,
    pub started_at: DateTime<Utc>,
    pub bytes_sent: u64,
    pub lag_events: u64,
    #[serde(default)]
    pub priority: u8,
    #[serde(default)]
    pub source_id: Option<String>,
    #[serde(default)]
    pub is_adult: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChannelSessionSnapshot {
    pub channel_id: String,
    pub channel_name: String,
    pub profile_id: String,
    pub state: FailoverState,
    pub active_stream_id: Option<String>,
    pub active_source_id: Option<String>,
    pub client_count: usize,
    pub bitrate_bps: u64,
    pub bytes_total: u64,
    pub failovers_total: u64,
    pub buffer_fill_pct: u8,
    pub started_at: DateTime<Utc>,
    #[serde(default)]
    pub is_adult: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TelemetrySnapshot {
    pub active_channels: usize,
    pub active_clients: usize,
    pub total_bitrate_bps: u64,
    pub max_active_channels: usize,
    pub max_total_clients: usize,
    pub channels: Vec<ChannelSessionSnapshot>,
    pub clients: Vec<ClientSessionInfo>,
    pub provider_slots: Vec<ProviderSlotStatus>,
    pub at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderSlotStatus {
    pub source_id: String,
    pub max_connections: usize,
    pub in_use: usize,
    pub available: usize,
}

#[derive(Debug, Clone, Default)]
pub struct ClientConnectMeta {
    pub token_id: Option<String>,
    pub client_name: String,
    pub client_ip: String,
    pub protocol: String,
    pub max_concurrent_streams: u32,
    pub is_admin: bool,
    pub requested_session_id: Option<String>,
    pub owner_key: Option<String>,
    pub priority: u8,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebWatchGrant {
    pub sc: String,
    pub id: String,
    pub exp: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JfStreamGrant {
    pub ch: String,
    pub sid: String,
    pub owner: String,
    pub exp: i64,
}

#[derive(Debug, Clone)]
struct JfLiveStreamReservation {
    owner_key: String,
    #[allow(dead_code)]
    channel_id: String,
    expires_at: Instant,
}

/// Validate `^[A-Za-z0-9_-]{8,64}$` for requested client session IDs.
pub fn is_valid_client_session_id(raw: &str) -> bool {
    (8..=64).contains(&raw.len())
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

pub enum SubscribeOutcome {
    Stream(Box<ClientStreamHandle>),
    Redirect(Zeroizing<String>),
}

enum SessionControlCmd {
    ForceFailover,
    Reconnect,
    Shutdown,
}

struct ActiveClientEntry {
    conn_nonce: u64,
    info: ClientSessionInfo,
    owner_key: Option<String>,
    bytes_sent: Arc<AtomicU64>,
    lag_events: Arc<AtomicU64>,
    kick: CancellationToken,
}

struct ChannelSession {
    channel_id: String,
    channel_name: String,
    profile_id: String,
    is_adult: bool,
    tx: broadcast::Sender<StreamChunk>,
    prebuffer: Mutex<TsPrebuffer>,
    state: Mutex<FailoverState>,
    state_notify: Notify,
    active_stream_id: Mutex<Option<String>>,
    active_source_id: Mutex<Option<String>>,
    client_count: AtomicUsize,
    bitrate_bps: AtomicU64,
    bytes_total: AtomicU64,
    failovers_total: AtomicU64,
    started_at: DateTime<Utc>,
    drain_notify: Notify,
    shutdown: CancellationToken,
    ctrl_tx: tokio::sync::mpsc::UnboundedSender<SessionControlCmd>,
}

impl ChannelSession {
    fn set_state(&self, next: FailoverState) {
        *self.state.lock().unwrap_or_else(|e| e.into_inner()) = next;
        self.state_notify.notify_waiters();
    }

    fn snapshot(&self) -> ChannelSessionSnapshot {
        ChannelSessionSnapshot {
            channel_id: self.channel_id.clone(),
            channel_name: self.channel_name.clone(),
            profile_id: self.profile_id.clone(),
            state: *self.state.lock().unwrap_or_else(|e| e.into_inner()),
            active_stream_id: self
                .active_stream_id
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone(),
            active_source_id: self
                .active_source_id
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone(),
            client_count: self.client_count.load(Ordering::SeqCst),
            bitrate_bps: self.bitrate_bps.load(Ordering::Relaxed),
            bytes_total: self.bytes_total.load(Ordering::Relaxed),
            failovers_total: self.failovers_total.load(Ordering::Relaxed),
            buffer_fill_pct: self
                .prebuffer
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .fill_pct(),
            started_at: self.started_at,
            is_adult: self.is_adult,
        }
    }
}

struct ProviderSemEntry {
    permits_added: usize,
    target_cap: usize,
    sem: Arc<Semaphore>,
}

type SessionMap = HashMap<(String, String), Arc<ChannelSession>>;
type ProviderSemMap = HashMap<String, ProviderSemEntry>;

/// Pure-Rust 1-to-N MPEG-TS / HLS StreamHub with bounded fan-out, provider `Semaphore` slot
/// enforcement, per-client `AtomicU32` caps, slow-client lag eviction, and multi-stream failover.
#[derive(Clone)]
pub struct StreamHub {
    cfg: LiveTvModuleConfig,
    data_dir: PathBuf,
    db: Database,
    vault: SecretVault,
    http: HttpClientPool,
    admission: SharedAdmissionController,
    memory: Arc<MemoryPressureMonitor>,
    events: EventBus,
    sessions: Arc<RwLock<SessionMap>>,
    provider_sems: Arc<Mutex<ProviderSemMap>>,
    client_counters: Arc<Mutex<HashMap<String, Arc<AtomicU32>>>>,
    active_clients: Arc<RwLock<HashMap<String, ActiveClientEntry>>>,
    jf_streams: Arc<RwLock<HashMap<String, JfLiveStreamReservation>>>,
    telemetry_tx: broadcast::Sender<Value>,
}

impl StreamHub {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        cfg: LiveTvModuleConfig,
        data_dir: PathBuf,
        db: Database,
        vault: SecretVault,
        http: HttpClientPool,
        admission: SharedAdmissionController,
        memory: Arc<MemoryPressureMonitor>,
        events: EventBus,
    ) -> Self {
        let (telemetry_tx, _) = broadcast::channel(64);
        Self {
            cfg,
            data_dir,
            db,
            vault,
            http,
            admission,
            memory,
            events,
            sessions: Arc::new(RwLock::new(HashMap::new())),
            provider_sems: Arc::new(Mutex::new(HashMap::new())),
            client_counters: Arc::new(Mutex::new(HashMap::new())),
            active_clients: Arc::new(RwLock::new(HashMap::new())),
            jf_streams: Arc::new(RwLock::new(HashMap::new())),
            telemetry_tx,
        }
    }

    /// Mint a 10-minute Vault-HMAC watch/download grant (`wt_...`) scoped to `(scope, resource_id)`
    /// so browser `<video>` / `<a download>` requests never embed long-lived `web.auth_token`.
    pub fn mint_web_watch_token(&self, scope: &str, resource_id: &str) -> Result<String> {
        let grant = WebWatchGrant {
            sc: scope.to_string(),
            id: resource_id.to_string(),
            exp: Utc::now().timestamp().saturating_add(600),
        };
        let payload_json = serde_json::to_vec(&grant)
            .map_err(|e| MonarrError::Internal(format!("serialize web watch grant: {e}")))?;
        let payload_b64 = URL_SAFE_NO_PAD.encode(payload_json);
        let pepper = derive_livetv_pepper(&self.vault);
        let key = hmac::Key::new(hmac::HMAC_SHA256, pepper.as_slice());
        let msg = format!("monarr-web-watch-v1:{payload_b64}");
        let sig = hmac::sign(&key, msg.as_bytes());
        let sig_b64 = URL_SAFE_NO_PAD.encode(sig.as_ref());
        Ok(format!("wt_{payload_b64}.{sig_b64}"))
    }

    pub fn verify_web_watch_token(
        &self,
        raw_token: &str,
        expected_scope: &str,
        expected_resource_id: &str,
    ) -> bool {
        let Some(body) = raw_token.trim().strip_prefix("wt_") else {
            return false;
        };
        let Some((payload_b64, sig_b64)) = body.split_once('.') else {
            return false;
        };
        let Ok(sig_bytes) = URL_SAFE_NO_PAD.decode(sig_b64) else {
            return false;
        };
        let pepper = derive_livetv_pepper(&self.vault);
        let key = hmac::Key::new(hmac::HMAC_SHA256, pepper.as_slice());
        let msg = format!("monarr-web-watch-v1:{payload_b64}");
        if hmac::verify(&key, msg.as_bytes(), &sig_bytes).is_err() {
            return false;
        }
        let Ok(payload_bytes) = URL_SAFE_NO_PAD.decode(payload_b64) else {
            return false;
        };
        let Ok(grant) = serde_json::from_slice::<WebWatchGrant>(&payload_bytes) else {
            return false;
        };
        grant.exp > Utc::now().timestamp()
            && grant.sc == expected_scope
            && grant.id == expected_resource_id
    }

    pub(crate) async fn has_active_session(&self, channel_id: &str, profile_id: &str) -> bool {
        let session = {
            let map = self.sessions.read().await;
            let Some(sess) = map.get(&(channel_id.to_string(), profile_id.to_string())) else {
                return false;
            };
            Arc::clone(sess)
        };

        if session.ctrl_tx.is_closed()
            || session.shutdown.is_cancelled()
            || session.client_count.load(Ordering::SeqCst) == 0
        {
            return false;
        }

        let st = *session.state.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(st, FailoverState::Draining | FailoverState::Exhausted) {
            return false;
        }

        let clients = self.active_clients.read().await;
        clients.values().any(|c| {
            c.info.channel_id == channel_id
                && c.info.profile_id == profile_id
                && !c.kick.is_cancelled()
        })
    }

    pub fn has_available_provider_slot(&self, source_id: &str, max_connections: usize) -> bool {
        let cap = max_connections.max(1);
        let mut guard = self.provider_sems.lock().unwrap_or_else(|e| e.into_inner());
        let entry = Self::ensure_provider_entry(&mut guard, source_id, cap);
        let in_use = entry
            .permits_added
            .saturating_sub(entry.sem.available_permits());
        in_use < entry.target_cap && entry.sem.available_permits() > 0
    }

    /// Close sessions on `source_id` that have no clients left but still hold an upstream slot
    /// until their drain grace ends. Returns whether there were any.
    pub(crate) async fn release_idle_sessions_for_source(&self, source_id: &str) -> bool {
        let map = self.sessions.read().await;
        let mut released = false;
        for sess in map.values() {
            let on_source = sess
                .active_source_id
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_deref()
                == Some(source_id);
            if on_source && sess.client_count.load(Ordering::SeqCst) == 0 {
                released |= sess.ctrl_tx.send(SessionControlCmd::Shutdown).is_ok();
            }
        }
        released
    }

    /// Preempt the oldest non-DVR (`priority < 10`) active viewer/passthrough session on `source_id`
    /// so scheduled DVR recordings can reclaim an upstream slot immediately.
    pub async fn preempt_lowest_priority_for_source(&self, source_id: &str) -> Option<String> {
        let clients_snapshot: Vec<ActiveClientEntry> = {
            let guard = self.active_clients.read().await;
            guard
                .values()
                .map(|e| ActiveClientEntry {
                    conn_nonce: e.conn_nonce,
                    info: e.info.clone(),
                    owner_key: e.owner_key.clone(),
                    bytes_sent: Arc::clone(&e.bytes_sent),
                    lag_events: Arc::clone(&e.lag_events),
                    kick: e.kick.clone(),
                })
                .collect()
        };

        // 1. Prefer kicking oldest non-DVR passthrough stream bound directly to `source_id`.
        let mut pt_candidates: Vec<&ActiveClientEntry> = clients_snapshot
            .iter()
            .filter(|c| c.info.priority < 10 && c.info.source_id.as_deref() == Some(source_id))
            .collect();
        pt_candidates.sort_by_key(|c| c.info.started_at);
        if let Some(victim) = pt_candidates.first() {
            victim.kick.cancel();
            self.events.publish(MonarrEvent::LiveTvSessionChanged {
                channel_id: victim.info.channel_id.clone(),
                channel_name: victim.info.channel_name.clone(),
                client_session_id: victim.info.client_session_id.clone(),
                action: "preempted_by_dvr".into(),
                client_count: 0,
                at: Utc::now(),
            });
            return Some(victim.info.client_session_id.clone());
        }

        // 2. Otherwise pick oldest ChannelSession active on `source_id` that has NO DVR clients (`priority >= 10`).
        let mut session_candidates: Vec<((String, String), Arc<ChannelSession>)> = {
            let map = self.sessions.read().await;
            map.iter()
                .filter_map(|(k, sess)| {
                    let active_src = sess
                        .active_source_id
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone();
                    if active_src.as_deref() == Some(source_id) {
                        Some((k.clone(), Arc::clone(sess)))
                    } else {
                        None
                    }
                })
                .collect()
        };
        session_candidates.sort_by_key(|(_, sess)| sess.started_at);

        for ((ch_id, prof_id), sess) in session_candidates {
            let session_clients: Vec<&ActiveClientEntry> = clients_snapshot
                .iter()
                .filter(|c| c.info.channel_id == ch_id && c.info.profile_id == prof_id)
                .collect();
            if session_clients.iter().any(|c| c.info.priority >= 10) {
                continue;
            }
            for c in &session_clients {
                c.kick.cancel();
            }
            let _ = sess.ctrl_tx.send(SessionControlCmd::Shutdown);
            self.events.publish(MonarrEvent::LiveTvSessionChanged {
                channel_id: ch_id.clone(),
                channel_name: sess.channel_name.clone(),
                client_session_id: session_clients
                    .first()
                    .map(|c| c.info.client_session_id.clone())
                    .unwrap_or_else(|| ch_id.clone()),
                action: "preempted_by_dvr".into(),
                client_count: 0,
                at: Utc::now(),
            });
            return Some(ch_id);
        }

        None
    }

    pub async fn register_jf_live_stream(
        &self,
        live_stream_id: &str,
        owner_key: &str,
        channel_id: &str,
    ) {
        let mut guard = self.jf_streams.write().await;
        let now = Instant::now();
        guard.retain(|_, v| v.expires_at > now);
        if guard.len() >= 1024 {
            if let Some(oldest) = guard.keys().next().cloned() {
                guard.remove(&oldest);
            }
        }
        guard.insert(
            live_stream_id.to_string(),
            JfLiveStreamReservation {
                owner_key: owner_key.to_string(),
                channel_id: channel_id.to_string(),
                expires_at: now + Duration::from_secs(3600),
            },
        );
    }

    /// Check whether a Jellyfin live stream reservation is still active, unrevoked, and matches
    /// `(owner_key, channel_id)`.
    pub async fn is_jf_live_stream_active(
        &self,
        live_stream_id: &str,
        owner_key: &str,
        channel_id: &str,
    ) -> bool {
        let guard = self.jf_streams.read().await;
        let now = Instant::now();
        guard.get(live_stream_id).is_some_and(|res| {
            res.expires_at > now && res.owner_key == owner_key && res.channel_id == channel_id
        })
    }

    pub fn mint_jf_stream_token(
        &self,
        channel_id: &str,
        live_stream_id: &str,
        owner_key: &str,
    ) -> Result<String> {
        let grant = JfStreamGrant {
            ch: channel_id.to_string(),
            sid: live_stream_id.to_string(),
            owner: owner_key.to_string(),
            exp: Utc::now().timestamp().saturating_add(3600),
        };
        let payload_json = serde_json::to_vec(&grant)
            .map_err(|e| MonarrError::Internal(format!("serialize jf stream grant: {e}")))?;
        let payload_b64 = URL_SAFE_NO_PAD.encode(payload_json);
        let pepper = derive_livetv_pepper(&self.vault);
        let key = hmac::Key::new(hmac::HMAC_SHA256, pepper.as_slice());
        let msg = format!("monarr-jf-stream-v1:{payload_b64}");
        let sig = hmac::sign(&key, msg.as_bytes());
        let sig_b64 = URL_SAFE_NO_PAD.encode(sig.as_ref());
        Ok(format!("jfs_{payload_b64}.{sig_b64}"))
    }

    pub fn verify_jf_stream_token(
        &self,
        raw_token: &str,
        channel_id: &str,
        requested_client_id: Option<&str>,
    ) -> Option<JfStreamGrant> {
        let body = raw_token.trim().strip_prefix("jfs_")?;
        let (payload_b64, sig_b64) = body.split_once('.')?;
        let sig_bytes = URL_SAFE_NO_PAD.decode(sig_b64).ok()?;
        let pepper = derive_livetv_pepper(&self.vault);
        let key = hmac::Key::new(hmac::HMAC_SHA256, pepper.as_slice());
        let msg = format!("monarr-jf-stream-v1:{payload_b64}");
        hmac::verify(&key, msg.as_bytes(), &sig_bytes).ok()?;
        let payload_bytes = URL_SAFE_NO_PAD.decode(payload_b64).ok()?;
        let grant: JfStreamGrant = serde_json::from_slice(&payload_bytes).ok()?;
        if grant.exp <= Utc::now().timestamp() {
            return None;
        }
        if grant.ch != channel_id {
            return None;
        }
        if let Some(cid) = requested_client_id {
            if cid != grant.sid {
                return None;
            }
        }
        Some(grant)
    }

    /// Acquire a bounded guard for passthrough VOD/timeshift HTTP proxy streams, enforcing
    /// `MemoryPressureLevel::Hard` shedding, per-token `AtomicU32` caps, `max_total_clients`,
    /// per-provider `Semaphore`, and registering the session in `active_clients` for live telemetry
    /// and `kick_client` cancellation.
    pub async fn acquire_passthrough_guard(
        &self,
        source_id: &str,
        max_connections: usize,
        channel_id: &str,
        channel_name: &str,
        client: ClientConnectMeta,
    ) -> Result<PassthroughGuard> {
        let pressure = self.memory.pressure_level();
        if pressure == MemoryPressureLevel::Hard && !client.is_admin {
            return Err(MonarrError::Policy(
                "shedding non-admin Live TV passthrough stream under Hard memory pressure".into(),
            ));
        }

        let client_session_id = match client.requested_session_id.as_deref() {
            Some(req_id) => {
                if !is_valid_client_session_id(req_id) {
                    return Err(MonarrError::Parse(
                        "invalid client_id format (expected ^[A-Za-z0-9_-]{8,64}$)".into(),
                    ));
                }
                req_id.to_string()
            }
            None => format!("pt-{}", &Uuid::new_v4().simple().to_string()[..12]),
        };

        let client_slot_guard = if let Some(tok_id) = &client.token_id {
            let cap = client.max_concurrent_streams.max(1);
            let counter = self.get_or_create_client_counter(tok_id);
            let mut cur = counter.load(Ordering::SeqCst);
            loop {
                if cur >= cap {
                    return Err(MonarrError::RateLimited {
                        retry_after_ms: 5_000,
                    });
                }
                match counter.compare_exchange(cur, cur + 1, Ordering::SeqCst, Ordering::SeqCst) {
                    Ok(_) => break,
                    Err(actual) => cur = actual,
                }
            }
            Some(ClientSlotGuard { counter })
        } else {
            None
        };

        let Some(provider_permit) = self.try_acquire_provider_permit(source_id, max_connections)
        else {
            return Err(MonarrError::RateLimited {
                retry_after_ms: 5_000,
            });
        };

        let bytes_sent = Arc::new(AtomicU64::new(0));
        let lag_events = Arc::new(AtomicU64::new(0));
        let kick = CancellationToken::new();
        let conn_nonce = NEXT_CONN_NONCE.fetch_add(1, Ordering::Relaxed);

        {
            let mut clients_guard = self.active_clients.write().await;
            if clients_guard.len() >= self.cfg.max_total_clients.max(1) {
                return Err(MonarrError::RateLimited {
                    retry_after_ms: 5_000,
                });
            }
            if clients_guard.contains_key(&client_session_id) {
                return Err(MonarrError::Policy(
                    "client session id already active".into(),
                ));
            }
            clients_guard.insert(
                client_session_id.clone(),
                ActiveClientEntry {
                    conn_nonce,
                    info: ClientSessionInfo {
                        client_session_id: client_session_id.clone(),
                        channel_id: channel_id.to_string(),
                        channel_name: channel_name.to_string(),
                        profile_id: "passthrough".into(),
                        token_id: client.token_id.clone(),
                        client_name: client.client_name.clone(),
                        client_ip: client.client_ip.clone(),
                        protocol: client.protocol.clone(),
                        started_at: Utc::now(),
                        bytes_sent: 0,
                        lag_events: 0,
                        priority: client.priority,
                        source_id: Some(source_id.to_string()),
                        is_adult: false,
                    },
                    owner_key: client.owner_key.clone(),
                    bytes_sent: Arc::clone(&bytes_sent),
                    lag_events,
                    kick: kick.clone(),
                },
            );
        }

        Ok(PassthroughGuard {
            hub: self.clone(),
            client_session_id,
            conn_nonce,
            bytes_sent,
            kick,
            _provider_permit: provider_permit,
            _client_slot_guard: client_slot_guard,
        })
    }

    /// Subscribe a downstream client to `(channel, profile)` and wait up to `wait_timeout` for
    /// the supervisor to reach `FailoverState::Streaming` before returning (so HTTP handlers avoid
    /// committing `200 OK` on an exhausted or dead channel).
    pub async fn subscribe_channel_ready(
        &self,
        channel: &LiveTvChannelRow,
        profile: &LiveTvStreamProfileRow,
        client: ClientConnectMeta,
        wait_timeout: Duration,
    ) -> Result<SubscribeOutcome> {
        let outcome = self.subscribe_channel(channel, profile, client).await?;
        let handle = match outcome {
            SubscribeOutcome::Redirect(u) => return Ok(SubscribeOutcome::Redirect(u)),
            SubscribeOutcome::Stream(h) => h,
        };

        let session = Arc::clone(&handle.session);
        let kick = handle.kick.clone();
        let deadline = tokio::time::Instant::now() + wait_timeout;
        loop {
            let notified = session.state_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            if kick.is_cancelled() {
                drop(handle);
                return Err(MonarrError::Policy("live stream was disconnected".into()));
            }
            if session.shutdown.is_cancelled() {
                drop(handle);
                return Err(MonarrError::Network(
                    "live channel unavailable (all upstream streams exhausted)".into(),
                ));
            }
            let st = *session.state.lock().unwrap_or_else(|e| e.into_inner());
            match st {
                FailoverState::Streaming => return Ok(SubscribeOutcome::Stream(handle)),
                FailoverState::Exhausted => {
                    drop(handle);
                    return Err(MonarrError::Network(
                        "live channel unavailable (all upstream streams exhausted)".into(),
                    ));
                }
                FailoverState::Connecting
                | FailoverState::FailingOver
                | FailoverState::Draining => {
                    if session.bytes_total.load(Ordering::Relaxed) > 0 {
                        return Ok(SubscribeOutcome::Stream(handle));
                    }
                }
            }

            let now = tokio::time::Instant::now();
            if now >= deadline {
                drop(handle);
                return Err(MonarrError::Network(
                    "timed out waiting for live channel upstream stream".into(),
                ));
            }
            let rem = deadline - now;
            tokio::select! {
                _ = kick.cancelled() => {
                    drop(handle);
                    return Err(MonarrError::Policy("live stream was disconnected".into()));
                }
                _ = session.shutdown.cancelled() => {
                    drop(handle);
                    return Err(MonarrError::Network(
                        "live channel unavailable (all upstream streams exhausted)".into(),
                    ));
                }
                _ = tokio::time::timeout(rem, notified) => {}
            }
        }
    }

    async fn resolve_channel_is_adult(&self, channel: &LiveTvChannelRow) -> bool {
        if let Some(ref gid) = channel.group_id {
            if let Ok(groups) = self.db.list_livetv_channel_groups(true, true).await {
                if let Some(g) = groups.iter().find(|g| &g.id == gid) {
                    return g.is_adult;
                }
            }
        }
        crate::curation::is_adult_group_name(&channel.name)
    }

    /// Subscribe a downstream client to `(channel, profile)`.
    ///
    /// - Enforces per-client `AtomicU32` cap (`RateLimited` -> HTTP 429) BEFORE touching upstream.
    /// - Enforces global `max_total_clients` & `max_active_channels` caps and `Hard` RSS shedding.
    /// - Shares one upstream connection across N viewers of the same `(channel_id, profile_id)`.
    pub async fn subscribe_channel(
        &self,
        channel: &LiveTvChannelRow,
        profile: &LiveTvStreamProfileRow,
        client: ClientConnectMeta,
    ) -> Result<SubscribeOutcome> {
        let pressure = self.memory.pressure_level();
        if pressure == MemoryPressureLevel::Hard && !client.is_admin {
            return Err(MonarrError::Policy(
                "shedding non-admin Live TV stream start under Hard memory pressure".into(),
            ));
        }

        let client_session_id = match client.requested_session_id.as_deref() {
            Some(req_id) => {
                if !is_valid_client_session_id(req_id) {
                    return Err(MonarrError::Parse(
                        "invalid client_id format (expected ^[A-Za-z0-9_-]{8,64}$)".into(),
                    ));
                }
                req_id.to_string()
            }
            None => format!("cli-{}", &Uuid::new_v4().simple().to_string()[..12]),
        };

        // Opt-in HTTP 302 redirect mode (requires explicit allow_redirect_expose == true).
        if profile.kind.eq_ignore_ascii_case("redirect") {
            if !profile.allow_redirect_expose {
                return Err(MonarrError::Policy(
                    "redirect profile disabled (allow_redirect_expose = 0)".into(),
                ));
            }
            let target = self.resolve_redirect_target(channel, profile).await?;
            return Ok(SubscribeOutcome::Redirect(target));
        }

        // Per-client concurrent stream cap (AtomicU32, checked before touching upstream).
        let client_slot_guard = if let Some(tok_id) = &client.token_id {
            let cap = client.max_concurrent_streams.max(1);
            let counter = self.get_or_create_client_counter(tok_id);
            let mut cur = counter.load(Ordering::SeqCst);
            loop {
                if cur >= cap {
                    return Err(MonarrError::RateLimited {
                        retry_after_ms: 5_000,
                    });
                }
                match counter.compare_exchange(cur, cur + 1, Ordering::SeqCst, Ordering::SeqCst) {
                    Ok(_) => break,
                    Err(actual) => cur = actual,
                }
            }
            Some(ClientSlotGuard { counter })
        } else {
            None
        };

        let bytes_sent = Arc::new(AtomicU64::new(0));
        let lag_events = Arc::new(AtomicU64::new(0));
        let kick = CancellationToken::new();
        let conn_nonce = NEXT_CONN_NONCE.fetch_add(1, Ordering::Relaxed);
        let is_adult = self.resolve_channel_is_adult(channel).await;

        // Reserve the global client slot + requested_session_id under the `active_clients` write
        // lock BEFORE spawning or joining a `ChannelSession` so competing `subscribe_channel` and
        // `acquire_passthrough_guard` calls cannot race past `max_total_clients` or leak sessions.
        {
            let mut clients_guard = self.active_clients.write().await;
            if clients_guard.len() >= self.cfg.max_total_clients.max(1) {
                return Err(MonarrError::RateLimited {
                    retry_after_ms: 5_000,
                });
            }
            if clients_guard.contains_key(&client_session_id) {
                return Err(MonarrError::Policy(
                    "client session id already active".into(),
                ));
            }
            clients_guard.insert(
                client_session_id.clone(),
                ActiveClientEntry {
                    conn_nonce,
                    info: ClientSessionInfo {
                        client_session_id: client_session_id.clone(),
                        channel_id: channel.id.clone(),
                        channel_name: channel.name.clone(),
                        profile_id: profile.id.clone(),
                        token_id: client.token_id.clone(),
                        client_name: client.client_name.clone(),
                        client_ip: client.client_ip.clone(),
                        protocol: client.protocol.clone(),
                        started_at: Utc::now(),
                        bytes_sent: 0,
                        lag_events: 0,
                        priority: client.priority,
                        source_id: None,
                        is_adult,
                    },
                    owner_key: client.owner_key.clone(),
                    bytes_sent: Arc::clone(&bytes_sent),
                    lag_events: Arc::clone(&lag_events),
                    kick: kick.clone(),
                },
            );
        }

        let mut client_reservation = ActiveClientReservationGuard {
            hub: self,
            client_session_id: &client_session_id,
            conn_nonce,
            armed: true,
        };

        let key = (channel.id.clone(), profile.id.clone());
        let session_res = {
            let mut map = self.sessions.write().await;
            if let Some(existing) = map.get(&key) {
                let st = *existing.state.lock().unwrap_or_else(|e| e.into_inner());
                if st != FailoverState::Exhausted && !existing.shutdown.is_cancelled() {
                    Ok(Arc::clone(existing))
                } else {
                    map.remove(&key);
                    self.spawn_channel_session_locked(
                        &mut map, channel, profile, pressure, is_adult,
                    )
                }
            } else {
                self.spawn_channel_session_locked(&mut map, channel, profile, pressure, is_adult)
            }
        };
        let session = match session_res {
            Ok(s) => s,
            Err(err) => {
                client_reservation.armed = false;
                let mut guard = self.active_clients.write().await;
                if guard
                    .get(&client_session_id)
                    .is_some_and(|e| e.conn_nonce == conn_nonce)
                {
                    guard.remove(&client_session_id);
                }
                return Err(err);
            }
        };

        let rx = session.tx.subscribe();
        let prebuffer_chunks: VecDeque<Bytes> = {
            let pb = session.prebuffer.lock().unwrap_or_else(|e| e.into_inner());
            pb.snapshot_for_join().into()
        };

        let new_count = session.client_count.fetch_add(1, Ordering::SeqCst) + 1;
        session.drain_notify.notify_waiters();
        client_reservation.armed = false;
        drop(client_reservation);

        self.events.publish(MonarrEvent::LiveTvSessionChanged {
            channel_id: channel.id.clone(),
            channel_name: channel.name.clone(),
            client_session_id: client_session_id.clone(),
            action: "connected".into(),
            client_count: new_count,
            at: Utc::now(),
        });

        Ok(SubscribeOutcome::Stream(Box::new(ClientStreamHandle {
            hub: self.clone(),
            session,
            client_session_id,
            conn_nonce,
            prebuffer_chunks,
            rx,
            bytes_sent,
            lag_events,
            lag_timestamps: VecDeque::with_capacity(SLOW_CLIENT_LAG_THRESHOLD + 2),
            kick,
            _client_slot_guard: client_slot_guard,
            closed: false,
        })))
    }

    fn spawn_channel_session_locked(
        &self,
        map: &mut HashMap<(String, String), Arc<ChannelSession>>,
        channel: &LiveTvChannelRow,
        profile: &LiveTvStreamProfileRow,
        pressure: MemoryPressureLevel,
        is_adult: bool,
    ) -> Result<Arc<ChannelSession>> {
        if map.len() >= self.cfg.max_active_channels.max(1) {
            return Err(MonarrError::RateLimited {
                retry_after_ms: 5_000,
            });
        }

        // Halve broadcast ring buffer capacity to 32 (<=1 MiB) under Hard RSS pressure.
        let base_ring = self.cfg.ring_buffer_chunks.clamp(16, 256);
        let ring_cap = if pressure == MemoryPressureLevel::Hard {
            (base_ring / 2).clamp(16, 32)
        } else {
            base_ring
        };
        let (tx, _) = broadcast::channel(ring_cap);
        let (ctrl_tx, ctrl_rx) = tokio::sync::mpsc::unbounded_channel();

        let session = Arc::new(ChannelSession {
            channel_id: channel.id.clone(),
            channel_name: channel.name.clone(),
            profile_id: profile.id.clone(),
            is_adult,
            tx,
            prebuffer: Mutex::new(TsPrebuffer::new(TS_PREBUFFER_MAX_CHUNKS)),
            state: Mutex::new(FailoverState::Connecting),
            state_notify: Notify::new(),
            active_stream_id: Mutex::new(None),
            active_source_id: Mutex::new(None),
            client_count: AtomicUsize::new(0),
            bitrate_bps: AtomicU64::new(0),
            bytes_total: AtomicU64::new(0),
            failovers_total: AtomicU64::new(0),
            started_at: Utc::now(),
            drain_notify: Notify::new(),
            shutdown: CancellationToken::new(),
            ctrl_tx,
        });

        let key = (channel.id.clone(), profile.id.clone());
        map.insert(key, Arc::clone(&session));

        let hub = self.clone();
        let ch_clone = channel.clone();
        let prof_clone = profile.clone();
        let sess_clone = Arc::clone(&session);
        tokio::spawn(async move {
            hub.run_channel_supervisor(sess_clone, ch_clone, prof_clone, ctrl_rx)
                .await;
        });

        Ok(session)
    }

    async fn resolve_redirect_target(
        &self,
        channel: &LiveTvChannelRow,
        profile: &LiveTvStreamProfileRow,
    ) -> Result<Zeroizing<String>> {
        let candidates = self
            .db
            .list_livetv_channel_bound_streams(&channel.id)
            .await?;
        let sources: HashMap<String, LiveTvSourceRow> = self
            .db
            .list_livetv_sources()
            .await?
            .into_iter()
            .map(|s| (s.id.clone(), s))
            .collect();
        for cand in candidates
            .iter()
            .filter(|c| c.binding.enabled && !c.stream.stale)
        {
            if let Some(src) = sources.get(&cand.stream.source_id) {
                if src.enabled {
                    let up =
                        resolve_stream_upstream(&self.db, &self.vault, src, &cand.stream, profile)
                            .await?;
                    return Ok(up.dial_url.clone());
                }
            }
        }
        Err(MonarrError::NotFound(format!(
            "no enabled stream bound to channel '{}'",
            channel.name
        )))
    }

    async fn run_channel_supervisor(
        self,
        session: Arc<ChannelSession>,
        channel: LiveTvChannelRow,
        default_profile: LiveTvStreamProfileRow,
        mut ctrl_rx: tokio::sync::mpsc::UnboundedReceiver<SessionControlCmd>,
    ) {
        let mut tracker = FailoverTracker::new();
        let mut seq_counter = 0u64;
        let mut force_ignore_cooldown = false;
        let drain_grace = Duration::from_secs(self.cfg.drain_grace_secs.max(1));

        'supervisor: loop {
            // Check if no clients remain before starting a new upstream attempt.
            if session.client_count.load(Ordering::SeqCst) == 0 {
                session.set_state(FailoverState::Draining);
                if self
                    .wait_drain_grace(&session, &mut ctrl_rx, drain_grace)
                    .await
                {
                    break 'supervisor;
                }
            }

            let candidates = match self.db.list_livetv_channel_bound_streams(&channel.id).await {
                Ok(c) => c,
                Err(e) => {
                    warn!(channel = %channel.id, error = %e, "failed loading bound streams");
                    session.set_state(FailoverState::Exhausted);
                    break 'supervisor;
                }
            };
            let sources: HashMap<String, LiveTvSourceRow> =
                match self.db.list_livetv_sources().await {
                    Ok(list) => list.into_iter().map(|s| (s.id.clone(), s)).collect(),
                    Err(_) => {
                        session.set_state(FailoverState::Exhausted);
                        break 'supervisor;
                    }
                };

            let ignore_cd = std::mem::replace(&mut force_ignore_cooldown, false);
            let Some(candidate) = tracker.pick_next_candidate(&candidates, ignore_cd) else {
                session.set_state(FailoverState::Exhausted);
                self.events.publish(MonarrEvent::LiveTvChannelUnavailable {
                    channel_id: channel.id.clone(),
                    channel_name: channel.name.clone(),
                    attempted_streams: tracker.tried_streams.len(),
                    reason: "all bound streams exhausted or unavailable".into(),
                    at: Utc::now(),
                });
                break 'supervisor;
            };

            let Some(source) = sources.get(&candidate.stream.source_id) else {
                if !tracker.register_failure(&candidate.stream.id) {
                    session.set_state(FailoverState::Exhausted);
                    break 'supervisor;
                }
                continue;
            };

            if !source.enabled {
                if !tracker.register_failure(&candidate.stream.id) {
                    session.set_state(FailoverState::Exhausted);
                    break 'supervisor;
                }
                continue;
            }

            // Acquire per-provider Semaphore slot non-blockingly so an exhausted provider
            // immediately fails over to an alternate provider without oversubscription on resize.
            let max_conns = usize::try_from(source.max_connections.max(1)).unwrap_or(1);
            let Some(provider_permit) = self.try_acquire_provider_permit(&source.id, max_conns)
            else {
                warn!(
                    channel = %channel.id,
                    source = %source.id,
                    stream = %candidate.stream.id,
                    "provider connection slots exhausted; failing over"
                );
                let prev_id = candidate.stream.id.clone();
                if !tracker.register_failure(&prev_id) {
                    session.set_state(FailoverState::Exhausted);
                    self.events.publish(MonarrEvent::LiveTvChannelUnavailable {
                        channel_id: channel.id.clone(),
                        channel_name: channel.name.clone(),
                        attempted_streams: tracker.tried_streams.len(),
                        reason: "provider connection limit reached on all candidates".into(),
                        at: Utc::now(),
                    });
                    break 'supervisor;
                }
                if let Some(next_c) = tracker.pick_next_candidate(&candidates, false) {
                    session.failovers_total.fetch_add(1, Ordering::Relaxed);
                    self.events.publish(MonarrEvent::LiveTvStreamFailover {
                        channel_id: channel.id.clone(),
                        channel_name: channel.name.clone(),
                        from_stream_id: prev_id,
                        to_stream_id: next_c.stream.id.clone(),
                        reason: "provider_slots_full".into(),
                        at: Utc::now(),
                    });
                } else if max_conns == 1 {
                    if let Some(backoff) = tracker.begin_same_provider_retry() {
                        force_ignore_cooldown = true;
                        tokio::select! {
                            cmd = ctrl_rx.recv() => {
                                if matches!(cmd, Some(SessionControlCmd::Shutdown)) {
                                    break 'supervisor;
                                }
                            }
                            _ = tokio::time::sleep(backoff) => {}
                        }
                    }
                }
                continue;
            };

            let eff_profile = if let Some(ov_id) = &candidate.binding.profile_override_id {
                self.db
                    .get_livetv_stream_profile(ov_id)
                    .await
                    .ok()
                    .flatten()
                    .unwrap_or_else(|| default_profile.clone())
            } else {
                default_profile.clone()
            };

            let upstream = match resolve_stream_upstream(
                &self.db,
                &self.vault,
                source,
                &candidate.stream,
                &eff_profile,
            )
            .await
            {
                Ok(u) => u,
                Err(err) => {
                    drop(provider_permit);
                    let reason = monarr_kernel::redact_error(&err);
                    self.record_stream_failure(
                        &candidate.stream.id,
                        candidate.stream.consecutive_failures,
                        &reason,
                    )
                    .await;
                    if !tracker.register_failure(&candidate.stream.id) {
                        session.set_state(FailoverState::Exhausted);
                        self.events.publish(MonarrEvent::LiveTvChannelUnavailable {
                            channel_id: channel.id.clone(),
                            channel_name: channel.name.clone(),
                            attempted_streams: tracker.tried_streams.len(),
                            reason,
                            at: Utc::now(),
                        });
                        break 'supervisor;
                    }
                    continue;
                }
            };

            // Avoid dialing upstream if shutdown was requested or all clients left during setup.
            if let Ok(SessionControlCmd::Shutdown) = ctrl_rx.try_recv() {
                drop(provider_permit);
                break 'supervisor;
            }
            if session.client_count.load(Ordering::SeqCst) == 0 {
                drop(provider_permit);
                continue 'supervisor;
            }

            session.set_state(FailoverState::Connecting);
            *session
                .active_stream_id
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(candidate.stream.id.clone());
            *session
                .active_source_id
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(source.id.clone());

            let attempt_cancel = CancellationToken::new();
            let sess_for_pump = Arc::clone(&session);
            let cfg_clone = self.cfg.clone();
            let http_clone = self.http.clone();
            let adm_clone = self.admission.clone();
            let mem_clone = Arc::clone(&self.memory);
            let data_dir_clone = self.data_dir.clone();
            let ch_id_clone = channel.id.clone();
            let attempt_cancel_pump = attempt_cancel.clone();

            let mut bitrate_window_start = Instant::now();
            let mut bitrate_window_bytes = 0u64;
            let mut started_streaming = false;
            let mut health_reset_needed = false;
            let mut starved = false;

            // Spawn a concurrent watcher for drain & admin control commands while pumping.
            let mut forced_cmd: Option<SessionControlCmd> = None;

            // Scope `pump_fut` inside an inner block so its borrows of `tracker`,
            // `health_reset_needed`, and `starved` are released immediately after the attempt ends.
            let attempt_res: Result<()> = {
                let pump_fut = pump_upstream_stream(
                    &cfg_clone,
                    &http_clone,
                    &adm_clone,
                    &mem_clone,
                    &data_dir_clone,
                    &ch_id_clone,
                    &upstream,
                    &eff_profile,
                    attempt_cancel_pump,
                    |event| match event {
                        PumpEvent::Ts { chunk, pat, pmt } => {
                            if !started_streaming {
                                started_streaming = true;
                                tracker.begin_streaming();
                                sess_for_pump.set_state(FailoverState::Streaming);
                            }
                            let n = chunk.len() as u64;
                            sess_for_pump.bytes_total.fetch_add(n, Ordering::Relaxed);
                            bitrate_window_bytes = bitrate_window_bytes.saturating_add(n);
                            let elapsed = bitrate_window_start.elapsed();
                            if elapsed >= Duration::from_secs(1) {
                                let bps = ((bitrate_window_bytes as f64 * 8.0)
                                    / elapsed.as_secs_f64())
                                    as u64;
                                sess_for_pump.bitrate_bps.store(bps, Ordering::Relaxed);
                                bitrate_window_start = Instant::now();
                                bitrate_window_bytes = 0;
                            }
                            if tracker.record_bytes(n) {
                                health_reset_needed = true;
                            }
                            // Only evaluate throughput starvation once streaming has begun so slow
                            // ffmpeg HLS startup cannot trigger premature 10s starvation aborts.
                            if started_streaming && tracker.check_starvation() {
                                starved = true;
                                return false;
                            }
                            {
                                let mut pb = sess_for_pump
                                    .prebuffer
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner());
                                pb.push(chunk.clone(), pat, pmt);
                            }
                            seq_counter = seq_counter.wrapping_add(1);
                            let _ = sess_for_pump.tx.send(StreamChunk {
                                seq: seq_counter,
                                data: chunk,
                            });
                            true
                        }
                        PumpEvent::HlsDiskBytes(delta) => {
                            if delta > 0 {
                                if !started_streaming {
                                    started_streaming = true;
                                    tracker.begin_streaming();
                                    sess_for_pump.set_state(FailoverState::Streaming);
                                }
                                sess_for_pump
                                    .bytes_total
                                    .fetch_add(delta, Ordering::Relaxed);
                                bitrate_window_bytes = bitrate_window_bytes.saturating_add(delta);
                                if tracker.record_bytes(delta) {
                                    health_reset_needed = true;
                                }
                            }
                            let elapsed = bitrate_window_start.elapsed();
                            if elapsed >= Duration::from_secs(1) {
                                let bps = ((bitrate_window_bytes as f64 * 8.0)
                                    / elapsed.as_secs_f64())
                                    as u64;
                                sess_for_pump.bitrate_bps.store(bps, Ordering::Relaxed);
                                bitrate_window_start = Instant::now();
                                bitrate_window_bytes = 0;
                            }
                            // Only evaluate throughput starvation once streaming has begun so slow
                            // ffmpeg HLS startup cannot trigger premature 10s starvation aborts.
                            if started_streaming && tracker.check_starvation() {
                                starved = true;
                                return false;
                            }
                            true
                        }
                    },
                );
                tokio::pin!(pump_fut);

                let mut drain_timer_active = false;
                let mut pre_drain_state = FailoverState::Connecting;
                let drain_sleep = tokio::time::sleep(drain_grace);
                tokio::pin!(drain_sleep);

                loop {
                    // Register and enable the waiter BEFORE checking `client_count` so a fast
                    // disconnect during async DB/vault/upstream setup can never be lost (LTV-04).
                    let drain_notified = session.drain_notify.notified();
                    tokio::pin!(drain_notified);
                    drain_notified.as_mut().enable();

                    if session.client_count.load(Ordering::SeqCst) == 0 {
                        if !drain_timer_active {
                            drain_timer_active = true;
                            drain_sleep
                                .as_mut()
                                .reset(tokio::time::Instant::now() + drain_grace);
                            let mut st = session.state.lock().unwrap_or_else(|e| e.into_inner());
                            pre_drain_state = *st;
                            *st = FailoverState::Draining;
                            drop(st);
                            session.state_notify.notify_waiters();
                        }
                    } else if drain_timer_active {
                        drain_timer_active = false;
                        let mut st = session.state.lock().unwrap_or_else(|e| e.into_inner());
                        if *st == FailoverState::Draining {
                            *st = pre_drain_state;
                            drop(st);
                            session.state_notify.notify_waiters();
                        }
                    }

                    tokio::select! {
                        res = &mut pump_fut => break res,
                        cmd = ctrl_rx.recv() => {
                            if let Some(c) = cmd {
                                forced_cmd = Some(c);
                                attempt_cancel.cancel();
                                let _ = (&mut pump_fut).await;
                                break Ok(());
                            }
                        }
                        _ = drain_notified => {}
                        _ = &mut drain_sleep, if drain_timer_active => {
                            if session.client_count.load(Ordering::SeqCst) == 0 {
                                attempt_cancel.cancel();
                                let _ = (&mut pump_fut).await;
                                forced_cmd = Some(SessionControlCmd::Shutdown);
                                break Ok(());
                            } else {
                                drain_timer_active = false;
                                let mut st = session.state.lock().unwrap_or_else(|e| e.into_inner());
                                if *st == FailoverState::Draining {
                                    *st = pre_drain_state;
                                    drop(st);
                                    session.state_notify.notify_waiters();
                                }
                            }
                        }
                    }
                }
            };

            // Cancel any remaining upstream pump tasks and IMMEDIATELY release the
            // provider Semaphore permit before cooldown, backoff, or failover!
            attempt_cancel.cancel();
            drop(provider_permit);
            session.bitrate_bps.store(0, Ordering::Relaxed);

            if health_reset_needed {
                let _ = self
                    .db
                    .update_livetv_stream_health(&candidate.stream.id, 0, None, None)
                    .await;
            }

            if let Some(cmd) = forced_cmd {
                match cmd {
                    SessionControlCmd::Shutdown => break 'supervisor,
                    SessionControlCmd::Reconnect => {
                        tracker.reset_for_reconnect();
                        continue 'supervisor;
                    }
                    SessionControlCmd::ForceFailover => {
                        let prev = candidate.stream.id.clone();
                        let _ = tracker.register_failure(&prev);
                        if let Some(next_c) = tracker.pick_next_candidate(&candidates, true) {
                            session.failovers_total.fetch_add(1, Ordering::Relaxed);
                            self.events.publish(MonarrEvent::LiveTvStreamFailover {
                                channel_id: channel.id.clone(),
                                channel_name: channel.name.clone(),
                                from_stream_id: prev,
                                to_stream_id: next_c.stream.id.clone(),
                                reason: "admin_force_failover".into(),
                                at: Utc::now(),
                            });
                        } else {
                            tracker.reset_for_reconnect();
                        }
                        continue 'supervisor;
                    }
                }
            }

            let fail_reason = if starved {
                "upstream_starvation_below_16kib_s".to_string()
            } else {
                match attempt_res {
                    Ok(()) => "upstream_stopped".to_string(),
                    Err(e) => monarr_kernel::redact_error(&e),
                }
            };

            // `candidate` was loaded before the attempt; a healthy run has reset the count since.
            let prev_failures = if health_reset_needed {
                0
            } else {
                candidate.stream.consecutive_failures
            };
            self.record_stream_failure(&candidate.stream.id, prev_failures, &fail_reason)
                .await;

            let can_continue = tracker.register_failure(&candidate.stream.id);
            if !can_continue {
                session.set_state(FailoverState::Exhausted);
                self.events.publish(MonarrEvent::LiveTvChannelUnavailable {
                    channel_id: channel.id.clone(),
                    channel_name: channel.name.clone(),
                    attempted_streams: tracker.tried_streams.len(),
                    reason: fail_reason,
                    at: Utc::now(),
                });
                break 'supervisor;
            }

            if let Some(next_c) = tracker.pick_next_candidate(&candidates, false) {
                session.failovers_total.fetch_add(1, Ordering::Relaxed);
                info!(
                    channel = %channel.id,
                    from = %candidate.stream.id,
                    to = %next_c.stream.id,
                    reason = %fail_reason,
                    "failing over Live TV channel to backup stream"
                );
                self.events.publish(MonarrEvent::LiveTvStreamFailover {
                    channel_id: channel.id.clone(),
                    channel_name: channel.name.clone(),
                    from_stream_id: candidate.stream.id.clone(),
                    to_stream_id: next_c.stream.id.clone(),
                    reason: fail_reason,
                    at: Utc::now(),
                });
            } else if let Some(backoff) = tracker.begin_same_provider_retry() {
                force_ignore_cooldown = true;
                info!(
                    channel = %channel.id,
                    stream = %candidate.stream.id,
                    retry = tracker.same_provider_retries,
                    backoff_ms = backoff.as_millis() as u64,
                    reason = %fail_reason,
                    "retrying Live TV reconnect on same provider after releasing upstream slot"
                );
                tokio::select! {
                    cmd = ctrl_rx.recv() => {
                        match cmd {
                            Some(SessionControlCmd::Shutdown) => break 'supervisor,
                            Some(SessionControlCmd::Reconnect) => {
                                tracker.reset_for_reconnect();
                            }
                            Some(SessionControlCmd::ForceFailover) | None => {}
                        }
                    }
                    _ = tokio::time::sleep(backoff) => {}
                }
            }
        }

        // Teardown: remove from active sessions map and signal shutdown so any remaining
        // `ClientStreamHandle`s (which hold `Arc<ChannelSession>`) close `next_chunk()` promptly.
        {
            let mut map = self.sessions.write().await;
            let key = (session.channel_id.clone(), session.profile_id.clone());
            if map.get(&key).is_some_and(|s| Arc::ptr_eq(s, &session)) {
                map.remove(&key);
            }
        }
        session.shutdown.cancel();
        session.state_notify.notify_waiters();
        debug!(channel = %session.channel_id, profile = %session.profile_id, "channel session torn down");
    }

    async fn wait_drain_grace(
        &self,
        session: &Arc<ChannelSession>,
        ctrl_rx: &mut tokio::sync::mpsc::UnboundedReceiver<SessionControlCmd>,
        grace: Duration,
    ) -> bool {
        let deadline = tokio::time::Instant::now() + grace;
        loop {
            // Register and enable the waiter BEFORE checking `client_count` so a concurrent
            // `subscribe_channel` increment + `notify_waiters()` can never be missed.
            let notified = session.drain_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if session.client_count.load(Ordering::SeqCst) > 0 {
                return false;
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return true;
            }
            let remaining = deadline - now;
            tokio::select! {
                cmd = ctrl_rx.recv() => {
                    if matches!(cmd, Some(SessionControlCmd::Shutdown)) {
                        return true;
                    }
                }
                _ = tokio::time::timeout(remaining, notified) => {}
            }
        }
    }

    async fn record_stream_failure(&self, stream_id: &str, prev_failures: i64, reason: &str) {
        let next_failures = prev_failures.saturating_add(1);
        let cooldown = cooldown_secs_for_failures(next_failures);
        let until = Utc::now().timestamp().saturating_add(cooldown);
        let _ = self
            .db
            .update_livetv_stream_health(
                stream_id,
                next_failures,
                Some(until),
                Some(reason.to_string()),
            )
            .await;
    }

    fn ensure_provider_entry<'a>(
        map: &'a mut ProviderSemMap,
        source_id: &str,
        max_conns: usize,
    ) -> &'a mut ProviderSemEntry {
        let cap = max_conns.max(1);
        let entry = map
            .entry(source_id.to_string())
            .or_insert_with(|| ProviderSemEntry {
                permits_added: cap,
                target_cap: cap,
                sem: Arc::new(Semaphore::new(cap)),
            });
        entry.target_cap = cap;
        if cap > entry.permits_added {
            entry.sem.add_permits(cap - entry.permits_added);
            entry.permits_added = cap;
        } else {
            // Reclaim idle surplus permits in place without replacing the semaphore (prevents oversubscription).
            while entry.permits_added > cap {
                if let Ok(permit) = entry.sem.try_acquire() {
                    permit.forget();
                    entry.permits_added -= 1;
                } else {
                    break;
                }
            }
        }
        entry
    }

    fn try_acquire_provider_permit(
        &self,
        source_id: &str,
        max_conns: usize,
    ) -> Option<OwnedSemaphorePermit> {
        let cap = max_conns.max(1);
        let mut guard = self.provider_sems.lock().unwrap_or_else(|e| e.into_inner());
        let entry = Self::ensure_provider_entry(&mut guard, source_id, cap);
        let in_use = entry
            .permits_added
            .saturating_sub(entry.sem.available_permits());
        if in_use >= entry.target_cap {
            return None;
        }
        Arc::clone(&entry.sem).try_acquire_owned().ok()
    }

    fn get_or_create_client_counter(&self, token_id: &str) -> Arc<AtomicU32> {
        let mut guard = self
            .client_counters
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        Arc::clone(
            guard
                .entry(token_id.to_string())
                .or_insert_with(|| Arc::new(AtomicU32::new(0))),
        )
    }

    /// Active connection count for a given client token (used by XC `active_cons`).
    pub fn active_connections_for_token(&self, token_id: &str) -> u32 {
        let guard = self
            .client_counters
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard
            .get(token_id)
            .map(|c| c.load(Ordering::SeqCst))
            .unwrap_or(0)
    }

    /// Snapshot of all active channels, connected clients, and provider slot usage.
    pub async fn telemetry_snapshot(&self) -> TelemetrySnapshot {
        let channels: Vec<ChannelSessionSnapshot> = {
            let map = self.sessions.read().await;
            map.values().map(|s| s.snapshot()).collect()
        };
        let clients: Vec<ClientSessionInfo> = {
            let map = self.active_clients.read().await;
            map.values()
                .map(|e| {
                    let mut info = e.info.clone();
                    info.bytes_sent = e.bytes_sent.load(Ordering::Relaxed);
                    info.lag_events = e.lag_events.load(Ordering::Relaxed);
                    info
                })
                .collect()
        };
        let provider_slots: Vec<ProviderSlotStatus> = {
            let guard = self.provider_sems.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .iter()
                .map(|(source_id, entry)| {
                    let in_use = entry
                        .permits_added
                        .saturating_sub(entry.sem.available_permits());
                    let avail = entry.target_cap.saturating_sub(in_use);
                    ProviderSlotStatus {
                        source_id: source_id.clone(),
                        max_connections: entry.target_cap,
                        in_use,
                        available: avail,
                    }
                })
                .collect()
        };
        let total_bitrate_bps = channels.iter().map(|c| c.bitrate_bps).sum();

        TelemetrySnapshot {
            active_channels: channels.len(),
            active_clients: clients.len(),
            total_bitrate_bps,
            max_active_channels: self.cfg.max_active_channels,
            max_total_clients: self.cfg.max_total_clients,
            channels,
            clients,
            provider_slots,
            at: Utc::now(),
        }
    }

    /// List active channel IDs (for orphan HLS directory cleanup).
    pub async fn active_channel_ids(&self) -> Vec<String> {
        let map = self.sessions.read().await;
        map.keys().map(|(cid, _)| cid.clone()).collect()
    }

    /// Publish a 1 Hz telemetry tick ONLY when `active_channels > 0 || active_clients > 0`.
    pub async fn publish_telemetry_tick_if_active(&self) {
        let snap = self.telemetry_snapshot().await;
        if snap.active_channels == 0 && snap.active_clients == 0 {
            return;
        }
        self.events.publish(MonarrEvent::LiveTvTelemetryTick {
            active_channels: snap.active_channels,
            active_clients: snap.active_clients,
            total_bitrate_bps: snap.total_bitrate_bps,
            at: snap.at,
        });
        if let Ok(val) = serde_json::to_value(&snap) {
            let _ = self.telemetry_tx.send(val);
        }
    }

    /// Subscribe to live JSON telemetry snapshots (used by SSE `/api/v1/livetv/telemetry/stream`).
    pub fn telemetry_subscribe(&self) -> broadcast::Receiver<Value> {
        self.telemetry_tx.subscribe()
    }

    /// Admin hook: disconnect a specific client session by `client_session_id`.
    pub async fn kick_client(&self, client_session_id: &str) -> Result<bool> {
        let kicked = {
            let map = self.active_clients.read().await;
            if let Some(entry) = map.get(client_session_id) {
                entry.kick.cancel();
                true
            } else {
                false
            }
        };
        let mut res_guard = self.jf_streams.write().await;
        let removed_res = res_guard.remove(client_session_id).is_some();
        Ok(kicked || removed_res)
    }

    /// Scoped disconnect hook for Jellyfin `/LiveTv/LiveStreams/Close`: enforces ownership unless
    /// `is_admin == true`, returning `MonarrError::Policy` (`403 Forbidden`) on owner mismatch.
    pub async fn kick_client_for_owner(
        &self,
        client_session_id: &str,
        caller_owner_key: &str,
        is_admin: bool,
    ) -> Result<bool> {
        {
            let map = self.active_clients.read().await;
            if let Some(entry) = map.get(client_session_id) {
                if !is_admin && entry.owner_key.as_deref() != Some(caller_owner_key) {
                    return Err(MonarrError::Policy(
                        "live stream belongs to another authenticated client".into(),
                    ));
                }
                entry.kick.cancel();
                drop(map);
                self.jf_streams.write().await.remove(client_session_id);
                return Ok(true);
            }
        }
        let mut res_guard = self.jf_streams.write().await;
        let now = Instant::now();
        res_guard.retain(|_, v| v.expires_at > now);
        if let Some(res) = res_guard.get(client_session_id) {
            if !is_admin && res.owner_key != caller_owner_key {
                return Err(MonarrError::Policy(
                    "live stream belongs to another authenticated client".into(),
                ));
            }
            res_guard.remove(client_session_id);
            return Ok(true);
        }
        Ok(false)
    }

    /// Admin hook: disconnect all active clients and shut down sessions for `channel_id`.
    pub async fn kick_channel(&self, channel_id: &str) -> Result<usize> {
        let mut kicked = 0usize;
        {
            let map = self.active_clients.read().await;
            for entry in map.values() {
                if entry.info.channel_id == channel_id {
                    entry.kick.cancel();
                    kicked += 1;
                }
            }
        }
        {
            let map = self.sessions.read().await;
            for ((cid, _), sess) in map.iter() {
                if cid == channel_id {
                    let _ = sess.ctrl_tx.send(SessionControlCmd::Shutdown);
                }
            }
        }
        {
            let mut res_guard = self.jf_streams.write().await;
            res_guard.retain(|_, v| v.channel_id != channel_id);
        }
        Ok(kicked)
    }

    /// Admin hook: trigger immediate failover on all active sessions for `channel_id`.
    pub async fn force_failover(&self, channel_id: &str) -> Result<usize> {
        let map = self.sessions.read().await;
        let mut signalled = 0usize;
        for ((cid, _), sess) in map.iter() {
            if cid == channel_id {
                let _ = sess.ctrl_tx.send(SessionControlCmd::ForceFailover);
                signalled += 1;
            }
        }
        Ok(signalled)
    }

    /// Admin hook: force reconnect on all active sessions for `channel_id`.
    pub async fn reconnect_channel(&self, channel_id: &str) -> Result<usize> {
        let map = self.sessions.read().await;
        let mut signalled = 0usize;
        for ((cid, _), sess) in map.iter() {
            if cid == channel_id {
                let _ = sess.ctrl_tx.send(SessionControlCmd::Reconnect);
                signalled += 1;
            }
        }
        Ok(signalled)
    }

    /// Gracefully shut down all active sessions (called on module stop).
    pub async fn shutdown_all(&self) {
        let map = self.sessions.read().await;
        for sess in map.values() {
            let _ = sess.ctrl_tx.send(SessionControlCmd::Shutdown);
        }
        let clients = self.active_clients.read().await;
        for c in clients.values() {
            c.kick.cancel();
        }
    }

    pub async fn list_sessions_json(&self) -> Value {
        let snap = self.telemetry_snapshot().await;
        let sessions: Vec<Value> = snap
            .channels
            .iter()
            .map(|ch| {
                let matching_clients: Vec<&ClientSessionInfo> = snap
                    .clients
                    .iter()
                    .filter(|c| c.channel_id == ch.channel_id && c.profile_id == ch.profile_id)
                    .collect();
                json!({
                    "channel_id": ch.channel_id,
                    "channel_name": ch.channel_name,
                    "profile_id": ch.profile_id,
                    "state": ch.state,
                    "active_stream_id": ch.active_stream_id,
                    "active_source_id": ch.active_source_id,
                    "client_count": ch.client_count,
                    "bitrate_bps": ch.bitrate_bps,
                    "bytes_total": ch.bytes_total,
                    "failover_count": ch.failovers_total,
                    "failovers_total": ch.failovers_total,
                    "buffer_fill_pct": ch.buffer_fill_pct,
                    "started_at": ch.started_at,
                    "is_adult": ch.is_adult,
                    "clients": matching_clients,
                })
            })
            .collect();
        json!({
            "active_channels": snap.active_channels,
            "active_clients": snap.active_clients,
            "total_bitrate_bps": snap.total_bitrate_bps,
            "sessions": sessions,
            "channels": snap.channels,
            "clients": snap.clients,
            "provider_slots": snap.provider_slots,
        })
    }
}

struct ClientSlotGuard {
    counter: Arc<AtomicU32>,
}

impl Drop for ClientSlotGuard {
    fn drop(&mut self) {
        let _ = self
            .counter
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |v| {
                Some(v.saturating_sub(1))
            });
    }
}

struct ActiveClientReservationGuard<'a> {
    hub: &'a StreamHub,
    client_session_id: &'a str,
    conn_nonce: u64,
    armed: bool,
}

impl Drop for ActiveClientReservationGuard<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if let Ok(mut guard) = self.hub.active_clients.try_write() {
            if guard
                .get(self.client_session_id)
                .is_some_and(|e| e.conn_nonce == self.conn_nonce)
            {
                guard.remove(self.client_session_id);
            }
        } else if let Ok(rt) = tokio::runtime::Handle::try_current() {
            let hub = self.hub.clone();
            let cid = self.client_session_id.to_string();
            let nonce = self.conn_nonce;
            rt.spawn(async move {
                let mut guard = hub.active_clients.write().await;
                if guard.get(&cid).is_some_and(|e| e.conn_nonce == nonce) {
                    guard.remove(&cid);
                }
            });
        }
    }
}

/// Guard for passthrough HTTP streams (`proxy_passthrough_http` VOD/timeshift) holding provider
/// semaphore, per-token stream cap, `active_clients` telemetry registration, and `kick` cancel.
pub struct PassthroughGuard {
    hub: StreamHub,
    client_session_id: String,
    conn_nonce: u64,
    bytes_sent: Arc<AtomicU64>,
    kick: CancellationToken,
    _provider_permit: OwnedSemaphorePermit,
    _client_slot_guard: Option<ClientSlotGuard>,
}

impl PassthroughGuard {
    pub fn client_session_id(&self) -> &str {
        &self.client_session_id
    }

    pub fn kick_token(&self) -> &CancellationToken {
        &self.kick
    }

    pub fn record_bytes(&self, n: u64) {
        self.bytes_sent.fetch_add(n, Ordering::Relaxed);
    }
}

impl Drop for PassthroughGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.hub.active_clients.try_write() {
            if guard
                .get(&self.client_session_id)
                .is_some_and(|e| e.conn_nonce == self.conn_nonce)
            {
                guard.remove(&self.client_session_id);
            }
        } else if let Ok(rt) = tokio::runtime::Handle::try_current() {
            let hub = self.hub.clone();
            let cid = self.client_session_id.clone();
            let nonce = self.conn_nonce;
            rt.spawn(async move {
                let mut guard = hub.active_clients.write().await;
                if guard.get(&cid).is_some_and(|e| e.conn_nonce == nonce) {
                    guard.remove(&cid);
                }
            });
        }
    }
}

/// Async stream handle returned to a downstream HTTP client.
/// Enforces slow-client lag eviction (`>3` lags in `10s`) without ever blocking upstream or peers.
pub struct ClientStreamHandle {
    hub: StreamHub,
    session: Arc<ChannelSession>,
    client_session_id: String,
    conn_nonce: u64,
    prebuffer_chunks: VecDeque<Bytes>,
    rx: broadcast::Receiver<StreamChunk>,
    bytes_sent: Arc<AtomicU64>,
    lag_events: Arc<AtomicU64>,
    lag_timestamps: VecDeque<Instant>,
    kick: CancellationToken,
    _client_slot_guard: Option<ClientSlotGuard>,
    closed: bool,
}

impl ClientStreamHandle {
    pub fn client_session_id(&self) -> &str {
        &self.client_session_id
    }

    /// Receive the next aligned MPEG-TS chunk for this client, or `None` when closed/evicted/kicked.
    pub async fn next_chunk(&mut self) -> Option<Bytes> {
        if self.closed || self.kick.is_cancelled() || self.session.shutdown.is_cancelled() {
            self.closed = true;
            return None;
        }
        if let Some(chunk) = self.prebuffer_chunks.pop_front() {
            self.bytes_sent
                .fetch_add(chunk.len() as u64, Ordering::Relaxed);
            return Some(chunk);
        }

        loop {
            tokio::select! {
                _ = self.kick.cancelled() => {
                    self.closed = true;
                    return None;
                }
                _ = self.session.shutdown.cancelled() => {
                    self.closed = true;
                    return None;
                }
                res = self.rx.recv() => {
                    match res {
                        Ok(sc) => {
                            self.bytes_sent.fetch_add(sc.data.len() as u64, Ordering::Relaxed);
                            return Some(sc.data);
                        }
                        Err(broadcast::error::RecvError::Lagged(skipped)) => {
                            let now = Instant::now();
                            self.lag_events.fetch_add(1, Ordering::Relaxed);
                            while let Some(front) = self.lag_timestamps.front() {
                                if now.saturating_duration_since(*front) > SLOW_CLIENT_LAG_WINDOW {
                                    self.lag_timestamps.pop_front();
                                } else {
                                    break;
                                }
                            }
                            self.lag_timestamps.push_back(now);
                            if self.lag_timestamps.len() > SLOW_CLIENT_LAG_THRESHOLD {
                                warn!(
                                    client_session_id = %self.client_session_id,
                                    channel = %self.session.channel_id,
                                    skipped,
                                    "SlowClientEvicted: client lagged >3 times within 10s"
                                );
                                self.closed = true;
                                return None;
                            }
                        }
                        Err(broadcast::error::RecvError::Closed) => {
                            self.closed = true;
                            return None;
                        }
                    }
                }
            }
        }
    }

    /// Convert into an `axum::body::Body`-compatible async byte stream.
    pub fn into_byte_stream(
        self,
    ) -> Pin<Box<dyn Stream<Item = std::result::Result<Bytes, std::io::Error>> + Send + 'static>>
    {
        Box::pin(futures::stream::unfold(self, |mut handle| async move {
            let chunk = handle.next_chunk().await?;
            Some((Ok(chunk), handle))
        }))
    }
}

impl Drop for ClientStreamHandle {
    fn drop(&mut self) {
        let prev = self
            .session
            .client_count
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |v| {
                Some(v.saturating_sub(1))
            })
            .unwrap_or(0);
        let remaining = prev.saturating_sub(1);
        if remaining == 0 {
            self.session.drain_notify.notify_waiters();
        }
        let hub = self.hub.clone();
        let cid = self.client_session_id.clone();
        let ch_id = self.session.channel_id.clone();
        let ch_name = self.session.channel_name.clone();
        hub.events.publish(MonarrEvent::LiveTvSessionChanged {
            channel_id: ch_id,
            channel_name: ch_name,
            client_session_id: cid.clone(),
            action: "disconnected".into(),
            client_count: remaining,
            at: Utc::now(),
        });
        if let Ok(mut guard) = self.hub.active_clients.try_write() {
            if guard
                .get(&cid)
                .is_some_and(|e| e.conn_nonce == self.conn_nonce)
            {
                guard.remove(&cid);
            }
        } else if let Ok(rt) = tokio::runtime::Handle::try_current() {
            let nonce = self.conn_nonce;
            rt.spawn(async move {
                let mut guard = hub.active_clients.write().await;
                if guard.get(&cid).is_some_and(|e| e.conn_nonce == nonce) {
                    guard.remove(&cid);
                }
            });
        }
    }
}

// Keep Poll/Context import clean if needed later; avoid unused warnings.
#[allow(dead_code)]
fn _assert_send<T: Send>(_: &T) {}
#[allow(dead_code)]
fn _dummy_poll(_: &mut Context<'_>) -> Poll<()> {
    Poll::Ready(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use monarr_kernel::{ContainerMemoryBudget, MIB};
    use std::path::Path;
    use tempfile::tempdir;
    use tokio::sync::Barrier;

    fn test_hub(cfg: LiveTvModuleConfig, dir: &Path) -> StreamHub {
        let db = Database::open(&dir.join("monarr.db")).unwrap();
        let vault = SecretVault::from_raw_key([0x42; 32]);
        let http = HttpClientPool::new().unwrap();
        let budget = ContainerMemoryBudget::from_cgroup_limit(Some(256 * MIB));
        let admission = SharedAdmissionController::new(&budget);
        let memory = Arc::new(MemoryPressureMonitor::new(budget));
        let events = EventBus::default();
        StreamHub::new(
            cfg,
            dir.to_path_buf(),
            db,
            vault,
            http,
            admission,
            memory,
            events,
        )
    }

    fn test_channel(id: &str) -> LiveTvChannelRow {
        let now = Utc::now().to_rfc3339();
        LiveTvChannelRow {
            id: id.to_string(),
            xc_stream_id: None,
            channel_number: Some(1.0),
            name: format!("Channel {id}"),
            slug: id.to_string(),
            group_id: None,
            logo_url_hint: None,
            logo_cache_key: None,
            epg_channel_id: None,
            epg_match_mode: "none".into(),
            dummy_epg_block_mins: 60,
            timeshift_mins: 0,
            stream_profile_id: Some("prof-1".into()),
            is_hd: true,
            is_favorite: false,
            catchup_mode: None,
            catchup_days: 0,
            catchup_source_template: None,
            enabled: true,
            created_at: now.clone(),
            updated_at: now,
        }
    }

    fn test_profile(id: &str) -> LiveTvStreamProfileRow {
        let now = Utc::now().to_rfc3339();
        LiveTvStreamProfileRow {
            id: id.to_string(),
            name: format!("Profile {id}"),
            kind: "ts".into(),
            output_format: "ts".into(),
            audio_codec: "copy".into(),
            hw_accel_override: None,
            ffmpeg_args_json: "[]".into(),
            user_agent_override: None,
            startup_timeout_secs: 10,
            read_timeout_secs: 10,
            allow_redirect_expose: false,
            is_default: true,
            created_at: now.clone(),
            updated_at: now,
        }
    }

    #[tokio::test]
    async fn subscribe_channel_enforces_max_total_clients_under_concurrency_without_leaks() {
        let dir = tempdir().unwrap();
        let cfg = LiveTvModuleConfig {
            max_total_clients: 3,
            max_active_channels: 16,
            drain_grace_secs: 60,
            ..Default::default()
        };
        let hub = test_hub(cfg, dir.path());
        let profile = test_profile("prof-1");

        let tasks = 24usize;
        let barrier = Arc::new(Barrier::new(tasks));
        let mut joins = Vec::with_capacity(tasks);
        for i in 0..tasks {
            let hub_c = hub.clone();
            let ch = test_channel(&format!("ch-race-{i}"));
            let prof = profile.clone();
            let bar = Arc::clone(&barrier);
            joins.push(tokio::spawn(async move {
                bar.wait().await;
                hub_c
                    .subscribe_channel(
                        &ch,
                        &prof,
                        ClientConnectMeta {
                            token_id: Some("tok-race".into()),
                            max_concurrent_streams: 32,
                            client_name: format!("client-{i}"),
                            ..Default::default()
                        },
                    )
                    .await
            }));
        }

        let mut handles = Vec::new();
        let mut rate_limited = 0usize;
        for j in joins {
            match j.await.unwrap() {
                Ok(SubscribeOutcome::Stream(h)) => handles.push(h),
                Ok(SubscribeOutcome::Redirect(_)) => panic!("unexpected redirect"),
                Err(MonarrError::RateLimited { .. }) => rate_limited += 1,
                Err(e) => panic!("unexpected error: {e}"),
            }
        }

        assert_eq!(handles.len(), 3, "must admit exact max_total_clients");
        assert_eq!(rate_limited, tasks - 3);
        let snap = hub.telemetry_snapshot().await;
        assert_eq!(snap.active_clients, 3, "must not overcommit active_clients");
        assert_eq!(snap.active_channels, 3, "must not leak ChannelSessions");
        assert_eq!(
            hub.active_connections_for_token("tok-race"),
            3,
            "must not leak per-token permits"
        );

        drop(handles);
        tokio::task::yield_now().await;
        assert_eq!(hub.active_connections_for_token("tok-race"), 0);
        hub.shutdown_all().await;
    }

    #[tokio::test]
    async fn subscribe_channel_and_passthrough_do_not_overcommit_last_slot() {
        let dir = tempdir().unwrap();
        let cfg = LiveTvModuleConfig {
            max_total_clients: 1,
            max_active_channels: 8,
            drain_grace_secs: 60,
            ..Default::default()
        };
        let hub = test_hub(cfg, dir.path());
        let profile = test_profile("prof-1");

        let sub_tasks = 8usize;
        let pt_tasks = 8usize;
        let barrier = Arc::new(Barrier::new(sub_tasks + pt_tasks));
        let mut sub_joins = Vec::with_capacity(sub_tasks);
        let mut pt_joins = Vec::with_capacity(pt_tasks);

        for i in 0..sub_tasks {
            let hub_c = hub.clone();
            let ch = test_channel(&format!("ch-mix-{i}"));
            let prof = profile.clone();
            let bar = Arc::clone(&barrier);
            sub_joins.push(tokio::spawn(async move {
                bar.wait().await;
                hub_c
                    .subscribe_channel(
                        &ch,
                        &prof,
                        ClientConnectMeta {
                            token_id: Some("tok-mix".into()),
                            max_concurrent_streams: 16,
                            ..Default::default()
                        },
                    )
                    .await
            }));
        }

        for i in 0..pt_tasks {
            let hub_c = hub.clone();
            let bar = Arc::clone(&barrier);
            pt_joins.push(tokio::spawn(async move {
                bar.wait().await;
                hub_c
                    .acquire_passthrough_guard(
                        "src-mix",
                        16,
                        &format!("pt-ch-{i}"),
                        "Passthrough",
                        ClientConnectMeta {
                            token_id: Some("tok-mix".into()),
                            max_concurrent_streams: 16,
                            ..Default::default()
                        },
                    )
                    .await
            }));
        }

        let mut sub_handles = Vec::new();
        let mut pt_guards = Vec::new();
        let mut rate_limited = 0usize;

        for j in sub_joins {
            match j.await.unwrap() {
                Ok(SubscribeOutcome::Stream(h)) => sub_handles.push(h),
                Ok(SubscribeOutcome::Redirect(_)) => panic!("unexpected redirect"),
                Err(MonarrError::RateLimited { .. }) => rate_limited += 1,
                Err(e) => panic!("unexpected subscribe error: {e}"),
            }
        }
        for j in pt_joins {
            match j.await.unwrap() {
                Ok(g) => pt_guards.push(g),
                Err(MonarrError::RateLimited { .. }) => rate_limited += 1,
                Err(e) => panic!("unexpected passthrough error: {e}"),
            }
        }

        assert_eq!(sub_handles.len() + pt_guards.len(), 1);
        assert_eq!(rate_limited, sub_tasks + pt_tasks - 1);
        let snap = hub.telemetry_snapshot().await;
        assert_eq!(snap.active_clients, 1);
        assert_eq!(hub.active_connections_for_token("tok-mix"), 1);

        drop(sub_handles);
        drop(pt_guards);
        tokio::task::yield_now().await;
        assert_eq!(hub.active_connections_for_token("tok-mix"), 0);
        hub.shutdown_all().await;

        // Also verify channel-cap rejection cleans up active_clients and per-token permits.
        let dir2 = tempdir().unwrap();
        let hub2 = test_hub(
            LiveTvModuleConfig {
                max_total_clients: 4,
                max_active_channels: 1,
                drain_grace_secs: 60,
                ..Default::default()
            },
            dir2.path(),
        );
        let ch_a = test_channel("ch-cap-a");
        let ch_b = test_channel("ch-cap-b");
        let h_a = match hub2
            .subscribe_channel(
                &ch_a,
                &profile,
                ClientConnectMeta {
                    token_id: Some("tok-cap".into()),
                    max_concurrent_streams: 4,
                    ..Default::default()
                },
            )
            .await
            .unwrap()
        {
            SubscribeOutcome::Stream(h) => h,
            SubscribeOutcome::Redirect(_) => panic!("unexpected redirect"),
        };
        let err_b = hub2
            .subscribe_channel(
                &ch_b,
                &profile,
                ClientConnectMeta {
                    token_id: Some("tok-cap".into()),
                    max_concurrent_streams: 4,
                    ..Default::default()
                },
            )
            .await;
        assert!(matches!(err_b, Err(MonarrError::RateLimited { .. })));
        let snap2 = hub2.telemetry_snapshot().await;
        assert_eq!(snap2.active_clients, 1);
        assert_eq!(snap2.active_channels, 1);
        assert_eq!(hub2.active_connections_for_token("tok-cap"), 1);
        drop(h_a);
        hub2.shutdown_all().await;
    }

    #[tokio::test]
    async fn has_active_session_reflects_healthy_shareable_sessions_only() {
        let dir = tempdir().unwrap();
        let hub = test_hub(
            LiveTvModuleConfig {
                max_total_clients: 8,
                max_active_channels: 8,
                drain_grace_secs: 60,
                ..Default::default()
            },
            dir.path(),
        );
        let ch = test_channel("ch-active-1");
        let prof = test_profile("prof-1");

        assert!(!hub.has_active_session(&ch.id, &prof.id).await);

        let handle = match hub
            .subscribe_channel(&ch, &prof, ClientConnectMeta::default())
            .await
            .unwrap()
        {
            SubscribeOutcome::Stream(h) => h,
            SubscribeOutcome::Redirect(_) => panic!("unexpected redirect"),
        };

        assert!(hub.has_active_session(&ch.id, &prof.id).await);
        assert!(!hub.has_active_session(&ch.id, "other-prof").await);

        // Draining session must not be reported active.
        {
            let map = hub.sessions.read().await;
            let sess = map.get(&(ch.id.clone(), prof.id.clone())).unwrap();
            *sess.state.lock().unwrap() = FailoverState::Draining;
        }
        assert!(!hub.has_active_session(&ch.id, &prof.id).await);

        // Exhausted session must not be reported active.
        {
            let map = hub.sessions.read().await;
            let sess = map.get(&(ch.id.clone(), prof.id.clone())).unwrap();
            *sess.state.lock().unwrap() = FailoverState::Exhausted;
        }
        assert!(!hub.has_active_session(&ch.id, &prof.id).await);

        // Restore to Streaming, then cancel the only client: must return false.
        {
            let map = hub.sessions.read().await;
            let sess = map.get(&(ch.id.clone(), prof.id.clone())).unwrap();
            *sess.state.lock().unwrap() = FailoverState::Streaming;
        }
        assert!(hub.has_active_session(&ch.id, &prof.id).await);
        assert!(hub.kick_client(handle.client_session_id()).await.unwrap());
        assert!(!hub.has_active_session(&ch.id, &prof.id).await);

        drop(handle);
        hub.shutdown_all().await;
    }

    #[tokio::test]
    async fn subscribe_channel_cancellation_while_waiting_on_sessions_cleans_up_reservation() {
        let dir = tempdir().unwrap();
        let hub = test_hub(
            LiveTvModuleConfig {
                max_total_clients: 1,
                max_active_channels: 8,
                drain_grace_secs: 60,
                ..Default::default()
            },
            dir.path(),
        );
        let ch = test_channel("ch-cancel-1");
        let prof = test_profile("prof-1");

        let sessions_lock = hub.sessions.write().await;
        {
            let fut = hub.subscribe_channel(
                &ch,
                &prof,
                ClientConnectMeta {
                    token_id: Some("tok-cancel".into()),
                    max_concurrent_streams: 1,
                    requested_session_id: Some("cli-cancel-1".into()),
                    ..Default::default()
                },
            );
            tokio::pin!(fut);
            tokio::select! {
                biased;
                _ = &mut fut => panic!("subscribe_channel should block while sessions write lock is held"),
                _ = tokio::task::yield_now() => {}
            }
        }
        drop(sessions_lock);

        let snap = hub.telemetry_snapshot().await;
        assert_eq!(
            snap.active_clients, 0,
            "cancelled subscribe must release active_clients slot"
        );
        assert_eq!(
            hub.active_connections_for_token("tok-cancel"),
            0,
            "cancelled subscribe must release per-token permit"
        );

        let handle = match hub
            .subscribe_channel(
                &ch,
                &prof,
                ClientConnectMeta {
                    token_id: Some("tok-cancel".into()),
                    max_concurrent_streams: 1,
                    requested_session_id: Some("cli-cancel-1".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap()
        {
            SubscribeOutcome::Stream(h) => h,
            SubscribeOutcome::Redirect(_) => panic!("unexpected redirect"),
        };
        assert_eq!(handle.client_session_id(), "cli-cancel-1");
        drop(handle);
        hub.shutdown_all().await;
    }

    #[tokio::test]
    async fn next_chunk_closes_promptly_when_session_tears_down_before_handle_drop() {
        let dir = tempdir().unwrap();
        let hub = test_hub(
            LiveTvModuleConfig {
                max_total_clients: 4,
                max_active_channels: 4,
                drain_grace_secs: 60,
                ..Default::default()
            },
            dir.path(),
        );
        let ch = test_channel("ch-teardown-1");
        let prof = test_profile("prof-1");

        let mut handle = match hub
            .subscribe_channel(&ch, &prof, ClientConnectMeta::default())
            .await
            .unwrap()
        {
            SubscribeOutcome::Stream(h) => h,
            SubscribeOutcome::Redirect(_) => panic!("unexpected redirect"),
        };

        let res = tokio::time::timeout(Duration::from_secs(2), handle.next_chunk())
            .await
            .expect("next_chunk must not hang when supervisor tears down session");
        assert!(res.is_none(), "exhausted/torn-down session must yield None");

        drop(handle);
        tokio::task::yield_now().await;
        let snap = hub.telemetry_snapshot().await;
        assert_eq!(snap.active_channels, 0);
        assert_eq!(snap.active_clients, 0);
        hub.shutdown_all().await;
    }
}
