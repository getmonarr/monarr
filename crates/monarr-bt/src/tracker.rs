use crate::bencode::{decode, BencodeValue};
use crate::config::{BtNativeConfig, EncryptionMode};
use chrono::{DateTime, Utc};
use monarr_core::{redact_url_secrets, MonarrError, Result};
use percent_encoding::{percent_encode, AsciiSet, NON_ALPHANUMERIC};
use rand::seq::SliceRandom;
use rand::{Rng, RngExt};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::net::UdpSocket;

mod seed;

/// RFC-3986 unreserved characters (`A-Z a-z 0-9 - . _ ~`) left unencoded in tracker query strings
/// so Peer-IDs like `-MN0100-...` match Gazelle/Ocelot regex expectations literally.
const RFC3986_UNRESERVED: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnnounceEvent {
    None,
    Started,
    Completed,
    Stopped,
}

impl AnnounceEvent {
    pub fn as_str(&self) -> Option<&'static str> {
        match self {
            Self::None => None,
            Self::Started => Some("started"),
            Self::Completed => Some("completed"),
            Self::Stopped => Some("stopped"),
        }
    }

    pub fn udp_code(&self) -> u32 {
        match self {
            Self::None => 0,
            Self::Completed => 1,
            Self::Started => 2,
            Self::Stopped => 3,
        }
    }
}

#[derive(Debug, Clone)]
pub struct AnnounceParams {
    pub announce_url: String,
    pub info_hash: [u8; 20],
    pub peer_id: [u8; 20],
    pub port: u16,
    pub uploaded: u64,
    pub downloaded: u64,
    pub left: u64,
    pub event: AnnounceEvent,
    pub numwant: u32,
    pub key: Option<String>,
    pub is_private: bool,
    pub corrupt: u64,
    pub tracker_id: Option<Vec<u8>>,
    pub encryption_mode: EncryptionMode,
    pub announce_dual_stack_ip: bool,
    pub listen_addr: String,
    pub announce_ipv4: Option<Ipv4Addr>,
    pub announce_ipv6: Option<Ipv6Addr>,
    pub approved_private_trackers: Vec<String>,
}

impl Default for AnnounceParams {
    fn default() -> Self {
        Self {
            announce_url: String::new(),
            info_hash: [0u8; 20],
            peer_id: [0u8; 20],
            port: 6881,
            uploaded: 0,
            downloaded: 0,
            left: 0,
            event: AnnounceEvent::None,
            numwant: 50,
            key: None,
            is_private: false,
            corrupt: 0,
            tracker_id: None,
            encryption_mode: EncryptionMode::Prefer,
            announce_dual_stack_ip: false,
            listen_addr: String::new(),
            announce_ipv4: None,
            announce_ipv6: None,
            approved_private_trackers: Vec::new(),
        }
    }
}

pub fn generate_session_key() -> String {
    let val: u32 = rand::rng().random();
    format!("{val:08X}")
}

#[derive(Debug, Clone)]
pub struct PreparedAnnounce {
    pub uploaded: u64,
    pub downloaded: u64,
    pub corrupt: u64,
    pub left: u64,
    pub event: AnnounceEvent,
    pub numwant: u32,
    pub key: String,
    pub tracker_id: Option<Vec<u8>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackerRetryDirective {
    Backoff,
    AfterSecs(u64),
    /// The tracker answered "not registered" for a torrent it previously acknowledged. That is
    /// indistinguishable from a tracker outage, so the session stays alive with its counters
    /// and retries at the tracker's own interval instead of going silent.
    Dormant,
    Never,
}

/// Dormant retries never run more often than this, whatever interval the tracker last gave.
pub const DORMANT_MIN_RETRY_SECS: u64 = 1800;
/// A dormant torrent is only declared permanently unregistered after this many consecutive
/// dormant failures spanning at least `DORMANT_PROMOTE_MIN_SECS`, and only while other
/// torrents on the same tracker host are announcing successfully.
pub const DORMANT_PROMOTE_MIN_FAILURES: u32 = 3;
pub const DORMANT_PROMOTE_MIN_SECS: u64 = 2 * 3600;

/// A private torrent leaves its tracker for a different one only after the active tracker
/// (every alias of it) has failed in this many consecutive announce rounds. One timeout must
/// not cost the whole swarm.
pub const SWITCH_MIN_FAILED_ROUNDS: u32 = 2;
/// Delivery attempts for a `stopped` owed to a tracker we switched away from.
pub const PARKED_STOP_MAX_ATTEMPTS: u32 = 5;

/// Identity of the tracker behind an announce URL. URLs that differ only in scheme or port
/// (`http`/`https`, `:80`/`:2710`) reach the same tracker and the same peer record, so moving
/// between them is a retry, not a BEP-27 tracker switch. IP-literal hosts keep their port:
/// nothing ties two ports on one address to one service.
pub fn tracker_identity(announce_url: &str) -> String {
    let Ok(u) = url::Url::parse(announce_url) else {
        return announce_url.to_string();
    };
    let host = match u.host() {
        Some(url::Host::Domain(d)) => d.trim_end_matches('.').to_ascii_lowercase(),
        Some(ip) => format!(
            "{ip}:{}",
            u.port_or_known_default()
                .map_or_else(String::new, |p| p.to_string())
        ),
        None => return announce_url.to_string(),
    };
    match u.query() {
        Some(q) => format!("{host}{}?{q}", u.path()),
        None => format!("{host}{}", u.path()),
    }
}

/// A final `stopped` (with the totals the old tracker never acknowledged) still owed to a
/// tracker we had to switch away from while it was unreachable.
#[derive(Debug, Clone)]
pub struct ParkedStop {
    pub announce_url: String,
    pub uploaded: u64,
    pub downloaded: u64,
    pub corrupt: u64,
    pub left: u64,
    pub key: String,
    pub tracker_id: Option<Vec<u8>>,
    pub attempts: u32,
}

/// Result of attempting to deliver one parked `stopped` announce.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParkedStopOutcome {
    Delivered,
    PermanentReject,
    Retryable,
}

/// Maximum number of parked `stopped` entries retained per torrent.
pub const PARKED_STOPS_MAX: usize = 8;

/// Snapshot of how the *other* torrents on one tracker host are doing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TrackerHostHealth {
    /// Torrents whose most recent announce to this host succeeded.
    pub healthy: usize,
    /// Torrents whose most recent announce to this host failed as "not registered".
    pub registration_failing: usize,
}

impl TrackerHostHealth {
    /// At least three torrents and at least half of the host's torrents report
    /// "not registered" at once: treat it as a tracker outage, not as deletions.
    pub fn outage_suspected(&self) -> bool {
        self.registration_failing >= 3
            && self.registration_failing * 2 >= self.registration_failing + self.healthy
    }

    /// Positive evidence that the host is up and serving other torrents normally.
    pub fn confirmed_healthy(&self) -> bool {
        self.healthy >= 1 && !self.outage_suspected()
    }
}

#[derive(Debug, Clone)]
pub struct TrackerFailure {
    pub reason: String,
    pub retry: TrackerRetryDirective,
    pub http_status: Option<u16>,
    /// `true` when `retry` came from an explicit BEP-31 `retry in` key rather than from
    /// heuristic classification of the failure text / HTTP status.
    pub tracker_directed: bool,
}

/// How long a never-yet-acknowledged session keeps retrying a "torrent not registered"
/// style failure before treating it as permanent. Trackers routinely answer this for a few
/// seconds to minutes after an upload, before the announce backend has ingested the torrent.
pub const REGISTRATION_GRACE_SECS: u64 = 600;

/// Failure reasons that are transient immediately after upload (tracker has not yet
/// registered the torrent) but permanent once the tracker has acknowledged us at least once.
pub fn is_registration_race_reason(reason: &str) -> bool {
    let lower = reason.to_ascii_lowercase();
    [
        "unregistered torrent",
        "torrent not registered",
        "torrent not found",
    ]
    .iter()
    .any(|p| lower.contains(p))
}

#[derive(Debug, Clone)]
pub enum AnnounceOutcome {
    Ok(AnnounceResponse),
    Failure(TrackerFailure),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnnounceTelemetryRecord {
    pub at: DateTime<Utc>,
    pub tracker_host: String,
    pub event: String,
    pub uploaded: u64,
    pub downloaded: u64,
    pub left: u64,
    pub numwant: u32,
    pub key: String,
    pub ok: bool,
    pub latency_ms: u64,
    pub peers_returned: usize,
    pub seeders: Option<u32>,
    pub leechers: Option<u32>,
    pub interval: Option<u64>,
    pub min_interval: Option<u64>,
    pub error: Option<String>,
}

#[derive(Debug, Clone)]
pub struct TrackerSession {
    pub session_key: String,
    pub session_started: bool,
    pub completed_sent: bool,
    pub completed_fire_count: u32,
    pub pending_started: bool,
    pub pending_completed: bool,
    pub pending_stopped: bool,
    pub session_uploaded: u64,
    pub session_downloaded: u64,
    pub session_corrupt: u64,
    pub tracker_id: Option<Vec<u8>>,
    pub active_tracker_url: Option<String>,
    pub dead_urls: HashSet<String>,
    /// Set once any tracker has acknowledged an announce for this torrent.
    pub ever_announced_ok: bool,
    /// Start of the current unbroken run of failed announces.
    pub first_failure_at: Option<Instant>,
    /// The most recent announce failed with a "not registered" style reason.
    pub registration_failing: bool,
    /// Consecutive dormant ("not registered" after acknowledgement) failures.
    pub dormant_failures: u32,
    /// Start of the current dormant run.
    pub dormant_since: Option<Instant>,
    /// Consecutive announce rounds in which every alias of the active tracker failed.
    pub active_failed_rounds: u32,
    /// Identities of trackers that acknowledged us while we still had data left to download.
    /// Only those may be told `completed`: a tracker that never saw the download cannot
    /// truthfully be told it finished.
    pub leeched_identities: HashSet<String>,
    /// `stopped` announces owed to trackers we switched away from.
    pub parked_stops: Vec<ParkedStop>,
    pub interval_secs: u64,
    pub min_interval_secs: u64,
    pub consecutive_failures: u32,
    pub last_announce_at: Option<Instant>,
    pub last_ok_instant: Option<Instant>,
    pub next_announce_at: Option<Instant>,
    pub tier_index: usize,
    pub recent_announces: VecDeque<AnnounceTelemetryRecord>,
}

impl TrackerSession {
    pub fn new(completed_sent: bool) -> Self {
        Self {
            session_key: generate_session_key(),
            session_started: false,
            completed_sent,
            completed_fire_count: u32::from(completed_sent),
            pending_started: false,
            pending_completed: false,
            pending_stopped: false,
            session_uploaded: 0,
            session_downloaded: 0,
            session_corrupt: 0,
            tracker_id: None,
            active_tracker_url: None,
            dead_urls: HashSet::new(),
            ever_announced_ok: false,
            first_failure_at: None,
            registration_failing: false,
            dormant_failures: 0,
            dormant_since: None,
            active_failed_rounds: 0,
            leeched_identities: HashSet::new(),
            parked_stops: Vec::new(),
            interval_secs: 1800,
            min_interval_secs: 60,
            consecutive_failures: 0,
            last_announce_at: None,
            last_ok_instant: None,
            next_announce_at: None,
            tier_index: 0,
            recent_announces: VecDeque::with_capacity(20),
        }
    }

    pub fn record_downloaded(&mut self, delta: u64) {
        self.session_downloaded = self.session_downloaded.saturating_add(delta);
    }

    pub fn record_uploaded(&mut self, delta: u64) {
        self.session_uploaded = self.session_uploaded.saturating_add(delta);
    }

    pub fn record_corrupt(&mut self, delta: u64) {
        self.session_corrupt = self.session_corrupt.saturating_add(delta);
    }

    /// Forget permanently-failed trackers (manual reannounce / resume). A session that was
    /// never acknowledged gets a fresh registration grace window and a pending `started`.
    pub fn clear_dead_urls(&mut self) {
        if !self.dead_urls.is_empty() {
            self.first_failure_at = None;
            self.consecutive_failures = 0;
            self.dormant_failures = 0;
            self.dormant_since = None;
        }
        self.dead_urls.clear();
    }

    /// Host (lowercased) of the most recent announce attempt, successful or not.
    pub fn last_announce_host(&self) -> Option<&str> {
        self.recent_announces
            .back()
            .map(|r| r.tracker_host.as_str())
    }

    /// Whether the most recent announce attempt succeeded.
    pub fn last_announce_ok(&self) -> bool {
        self.recent_announces.back().is_some_and(|r| r.ok)
    }

    /// Resolve the retry directive actually applied for `fail`.
    ///
    /// A heuristic `Never` for a "not registered" reason is never taken at face value:
    /// - on a torrent no tracker has acknowledged yet it is a short retry while the upload
    ///   registration grace window is open;
    /// - on a previously acknowledged torrent it is `Dormant` (slow retry, state kept), and
    ///   becomes permanent only with positive evidence that the tracker itself is healthy
    ///   (`host_health`) after repeated dormant failures.
    ///
    /// An explicit BEP-31 `retry in: never` is always honored.
    pub fn effective_retry_directive(
        &self,
        fail: &TrackerFailure,
        now: Instant,
        host_health: TrackerHostHealth,
    ) -> TrackerRetryDirective {
        if fail.retry != TrackerRetryDirective::Never
            || fail.tracker_directed
            || !is_registration_race_reason(&fail.reason)
        {
            return fail.retry;
        }
        if self.ever_announced_ok {
            let dormant_secs = self
                .dormant_since
                .map_or(0, |t| now.saturating_duration_since(t).as_secs());
            // `dormant_failures` counts failures already committed; this one is the next.
            let confirmed_gone = host_health.confirmed_healthy()
                && self.dormant_failures >= DORMANT_PROMOTE_MIN_FAILURES
                && dormant_secs >= DORMANT_PROMOTE_MIN_SECS;
            return if confirmed_gone {
                TrackerRetryDirective::Never
            } else {
                TrackerRetryDirective::Dormant
            };
        }
        let elapsed = self
            .first_failure_at
            .map_or(0, |t| now.saturating_duration_since(t).as_secs());
        if elapsed >= REGISTRATION_GRACE_SECS {
            return TrackerRetryDirective::Never;
        }
        let wait = match self.consecutive_failures {
            0 => 5,
            1 => 10,
            2 => 20,
            3 => 40,
            _ => 60,
        };
        TrackerRetryDirective::AfterSecs(wait)
    }

    /// The active tracker has permanently refused us and no alias of it remains, so there is
    /// nobody to send `stopped` to. Close the session locally instead of reporting its
    /// counters to an unrelated tracker.
    pub fn abandon_session(&mut self) {
        self.session_started = false;
        self.pending_started = false;
        self.pending_completed = false;
        self.pending_stopped = false;
        self.session_uploaded = 0;
        self.session_downloaded = 0;
        self.session_corrupt = 0;
        self.tracker_id = None;
        self.active_tracker_url = None;
        self.next_announce_at = None;
    }

    /// Reset per-tracker session state before failing over to a new private tracker (BEP-27).
    /// A `completed` that was still owed survives the switch only when `new_url`'s tracker
    /// already knows us as a downloader; `next_due_event` then sends it after `started`.
    pub fn reset_for_tracker_switch(&mut self, new_url: &str, completing_now: bool) {
        let owes_completed = (self.pending_completed || completing_now) && !self.completed_sent;
        self.session_started = false;
        self.pending_started = true;
        self.pending_completed =
            owes_completed && self.leeched_identities.contains(&tracker_identity(new_url));
        self.active_failed_rounds = 0;
        self.pending_stopped = false;
        self.session_uploaded = 0;
        self.session_downloaded = 0;
        self.session_corrupt = 0;
        self.tracker_id = None;
        self.active_tracker_url = None;
        self.consecutive_failures = 0;
        self.interval_secs = 1800;
        self.min_interval_secs = 60;
    }

    /// Pure read-only announce planning: never mutates `session_started`, `completed_sent`,
    /// or session counters before the network announce actually succeeds.
    pub fn plan_announce(
        &self,
        event: AnnounceEvent,
        left: u64,
        is_seeding: bool,
        now: Instant,
        force_ignore_min_interval: bool,
    ) -> Option<PreparedAnnounce> {
        match event {
            AnnounceEvent::Completed => {
                if self.completed_sent || !self.session_started {
                    return None;
                }
            }
            AnnounceEvent::None => {
                if !force_ignore_min_interval {
                    if let Some(last) = self.last_announce_at {
                        if now.saturating_duration_since(last).as_secs() < self.min_interval_secs {
                            return None;
                        }
                    }
                }
            }
            AnnounceEvent::Stopped => {
                if !self.session_started && !self.pending_stopped {
                    return None;
                }
            }
            AnnounceEvent::Started => {
                if self.session_started {
                    return None;
                }
            }
        }

        let numwant = match event {
            AnnounceEvent::Stopped => 0,
            AnnounceEvent::Started | AnnounceEvent::Completed | AnnounceEvent::None => {
                if is_seeding {
                    0
                } else {
                    50
                }
            }
        };

        Some(PreparedAnnounce {
            uploaded: self.session_uploaded,
            downloaded: self.session_downloaded,
            corrupt: self.session_corrupt,
            left,
            event,
            numwant,
            key: self.session_key.clone(),
            tracker_id: self.tracker_id.clone(),
        })
    }

    /// Park a `stopped` owed to a tracker we switched away from, deduplicating/replacing any
    /// existing entry for the same tracker identity and keeping at most `PARKED_STOPS_MAX` items.
    pub fn push_parked_stop(&mut self, owed: ParkedStop) {
        let id = tracker_identity(&owed.announce_url);
        self.parked_stops
            .retain(|p| tracker_identity(&p.announce_url) != id);
        self.parked_stops.push(owed);
        while self.parked_stops.len() > PARKED_STOPS_MAX {
            self.parked_stops.remove(0);
        }
    }

    fn push_telemetry(&mut self, rec: AnnounceTelemetryRecord) {
        while self.recent_announces.len() >= 20 {
            self.recent_announces.pop_front();
        }
        self.recent_announces.push_back(rec);
    }

    pub fn commit_announce_success(
        &mut self,
        announce_url: &str,
        prepared: &PreparedAnnounce,
        resp: &AnnounceResponse,
        latency_ms: u64,
        now: Instant,
    ) {
        let min_opt = resp.min_interval.map(|m| m.max(1));
        let interval = resp.interval.clamp(60, 7200).max(min_opt.unwrap_or(0));
        self.interval_secs = interval;
        if let Some(min_i) = min_opt {
            self.min_interval_secs = min_i;
        }
        self.consecutive_failures = 0;
        self.last_announce_at = Some(now);
        self.last_ok_instant = Some(now);
        self.ever_announced_ok = true;
        self.first_failure_at = None;
        self.registration_failing = false;
        self.dormant_failures = 0;
        self.dormant_since = None;
        self.active_failed_rounds = 0;
        if prepared.left > 0 && prepared.event != AnnounceEvent::Stopped {
            self.leeched_identities
                .insert(tracker_identity(announce_url));
        }

        if let Some(ref tid) = resp.tracker_id {
            self.tracker_id = Some(tid.clone());
        }

        match prepared.event {
            AnnounceEvent::Started => {
                self.session_started = true;
                self.pending_started = false;
                self.pending_stopped = false;
                self.active_tracker_url = Some(announce_url.to_string());
                // A `completed` carried across a tracker switch follows as soon as the
                // tracker's minimum interval allows, not a full interval later.
                let wait = if self.pending_completed && !self.completed_sent {
                    self.min_interval_secs.min(interval)
                } else {
                    interval
                };
                self.next_announce_at = Some(now + Duration::from_secs(wait));
            }
            AnnounceEvent::Completed => {
                self.completed_sent = true;
                self.completed_fire_count = self.completed_fire_count.saturating_add(1);
                self.pending_completed = false;
                self.active_tracker_url = Some(announce_url.to_string());
                if self.session_started {
                    self.next_announce_at = Some(now + Duration::from_secs(interval));
                }
            }
            AnnounceEvent::Stopped => {
                self.session_started = false;
                self.pending_started = false;
                self.pending_completed = false;
                self.pending_stopped = false;
                self.session_uploaded = 0;
                self.session_downloaded = 0;
                self.session_corrupt = 0;
                self.tracker_id = None;
                self.next_announce_at = None;
            }
            AnnounceEvent::None => {
                self.active_tracker_url = Some(announce_url.to_string());
                if self.session_started {
                    self.next_announce_at = Some(now + Duration::from_secs(interval));
                }
            }
        }

        let host = url::Url::parse(announce_url)
            .ok()
            .and_then(|u| u.host_str().map(str::to_ascii_lowercase))
            .unwrap_or_else(|| "unknown".to_string());
        self.push_telemetry(AnnounceTelemetryRecord {
            at: Utc::now(),
            tracker_host: host,
            event: prepared.event.as_str().unwrap_or("periodic").to_string(),
            uploaded: prepared.uploaded,
            downloaded: prepared.downloaded,
            left: prepared.left,
            numwant: prepared.numwant,
            key: prepared.key.clone(),
            ok: true,
            latency_ms,
            peers_returned: resp.peers.len(),
            seeders: resp.complete,
            leechers: resp.incomplete,
            interval: Some(resp.interval),
            min_interval: resp.min_interval,
            error: resp.warning_message.clone(),
        });
    }

    pub fn commit_announce_failure(
        &mut self,
        announce_url: &str,
        prepared: &PreparedAnnounce,
        err: &str,
        latency_ms: u64,
        now: Instant,
    ) {
        self.commit_announce_failure_with_directive(
            announce_url,
            prepared,
            err,
            TrackerRetryDirective::Backoff,
            &[],
            latency_ms,
            now,
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub fn commit_announce_failure_with_directive(
        &mut self,
        announce_url: &str,
        prepared: &PreparedAnnounce,
        err: &str,
        directive: TrackerRetryDirective,
        all_urls: &[String],
        latency_ms: u64,
        now: Instant,
    ) {
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        self.last_announce_at = Some(now);
        self.first_failure_at.get_or_insert(now);
        self.registration_failing = is_registration_race_reason(err);
        match prepared.event {
            AnnounceEvent::Started => {
                self.pending_started = true;
            }
            AnnounceEvent::Completed => {
                self.pending_completed = true;
            }
            AnnounceEvent::Stopped => {
                self.session_started = false;
                self.pending_started = false;
                self.pending_completed = false;
                // Preserve unacknowledged session_uploaded/session_downloaded and retain stop-retry state.
                self.pending_stopped = true;
            }
            AnnounceEvent::None => {}
        }

        match directive {
            TrackerRetryDirective::Never => {
                self.dead_urls.insert(announce_url.to_string());
                let all_dead =
                    !all_urls.is_empty() && all_urls.iter().all(|u| self.dead_urls.contains(u));
                if all_urls.is_empty() || all_dead {
                    self.pending_started = false;
                    self.pending_completed = false;
                    self.pending_stopped = false;
                    self.next_announce_at = None;
                } else {
                    self.next_announce_at = Some(now + Duration::from_secs(30));
                }
            }
            TrackerRetryDirective::Dormant => {
                self.dormant_failures = self.dormant_failures.saturating_add(1);
                self.dormant_since.get_or_insert(now);
                // Retry at the tracker's own cadence (never faster than 30 min or its
                // `min interval`), with +0..10% jitter so a recovering tracker is not hit by
                // every torrent in the same second.
                let base = self
                    .interval_secs
                    .max(DORMANT_MIN_RETRY_SECS)
                    .max(self.min_interval_secs);
                let jitter = rand::rng().random_range(0..=base / 10);
                self.next_announce_at = Some(now + Duration::from_secs(base + jitter));
            }
            TrackerRetryDirective::AfterSecs(secs) => {
                let wait = if prepared.event == AnnounceEvent::None {
                    secs.max(self.min_interval_secs)
                } else {
                    secs
                };
                self.next_announce_at = Some(now + Duration::from_secs(wait));
            }
            TrackerRetryDirective::Backoff => {
                let base_backoff = match self.consecutive_failures {
                    1 => 30,
                    2 => 60,
                    3 => 120,
                    _ => 300,
                };
                let backoff_secs = if prepared.event == AnnounceEvent::None {
                    base_backoff.max(self.min_interval_secs)
                } else {
                    base_backoff
                };
                self.next_announce_at = Some(now + Duration::from_secs(backoff_secs));
            }
        }

        let host = url::Url::parse(announce_url)
            .ok()
            .and_then(|u| u.host_str().map(str::to_ascii_lowercase))
            .unwrap_or_else(|| "unknown".to_string());
        self.push_telemetry(AnnounceTelemetryRecord {
            at: Utc::now(),
            tracker_host: host,
            event: prepared.event.as_str().unwrap_or("periodic").to_string(),
            uploaded: prepared.uploaded,
            downloaded: prepared.downloaded,
            left: prepared.left,
            numwant: prepared.numwant,
            key: prepared.key.clone(),
            ok: false,
            latency_ms,
            peers_returned: 0,
            seeders: None,
            leechers: None,
            interval: None,
            min_interval: None,
            error: Some(redact_error_urls(err)),
        });
    }

    pub fn next_due_event(&self, now: Instant) -> Option<AnnounceEvent> {
        let next = self.next_announce_at?;
        if now < next {
            return None;
        }
        if self.pending_stopped {
            Some(AnnounceEvent::Stopped)
        } else if self.pending_started && !self.session_started {
            Some(AnnounceEvent::Started)
        } else if self.pending_completed && self.session_started && !self.completed_sent {
            Some(AnnounceEvent::Completed)
        } else if self.session_started {
            Some(AnnounceEvent::None)
        } else {
            None
        }
    }
}

#[derive(Debug, Clone)]
pub struct AnnounceResponse {
    pub interval: u64,
    pub min_interval: Option<u64>,
    pub complete: Option<u32>,
    pub incomplete: Option<u32>,
    pub peers: Vec<SocketAddr>,
    pub warning_message: Option<String>,
    pub tracker_id: Option<Vec<u8>>,
}

pub async fn announce(
    http: &Client,
    params: &AnnounceParams,
    timeout: Duration,
) -> Result<AnnounceResponse> {
    announce_with_guard(
        http,
        params,
        timeout,
        true,
        None,
        None,
        crate::policy::ENGINE_WIRE_UA,
    )
    .await
}

pub async fn announce_with_guard(
    http: &Client,
    params: &AnnounceParams,
    timeout: Duration,
    ssrf_mitigation: bool,
    bind_interface: Option<&str>,
    proxy_url: Option<&str>,
    user_agent: &str,
) -> Result<AnnounceResponse> {
    match announce_outcome_with_guard(
        http,
        params,
        timeout,
        ssrf_mitigation,
        bind_interface,
        proxy_url,
        user_agent,
    )
    .await?
    {
        AnnounceOutcome::Ok(resp) => Ok(resp),
        AnnounceOutcome::Failure(fail) => Err(MonarrError::Transfer {
            backend: "native_bt".into(),
            message: format!("tracker failure: {}", fail.reason),
        }),
    }
}

pub async fn announce_outcome_with_guard(
    http: &Client,
    params: &AnnounceParams,
    timeout: Duration,
    ssrf_mitigation: bool,
    bind_interface: Option<&str>,
    proxy_url: Option<&str>,
    user_agent: &str,
) -> Result<AnnounceOutcome> {
    let policy_cfg = BtNativeConfig {
        ssrf_mitigation,
        approved_private_trackers: params.approved_private_trackers.clone(),
        ..Default::default()
    };
    announce_outcome_with_policy(
        http,
        params,
        &policy_cfg,
        timeout,
        ssrf_mitigation,
        bind_interface,
        proxy_url,
        user_agent,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn announce_outcome_with_policy(
    http: &Client,
    params: &AnnounceParams,
    policy_cfg: &BtNativeConfig,
    timeout: Duration,
    ssrf_mitigation: bool,
    bind_interface: Option<&str>,
    proxy_url: Option<&str>,
    user_agent: &str,
) -> Result<AnnounceOutcome> {
    announce_with_mode(
        http,
        params,
        policy_cfg,
        timeout,
        ssrf_mitigation,
        bind_interface,
        proxy_url,
        user_agent,
        false,
    )
    .await
}

/// Announce a complete private seed using the standalone owner's approved
/// origin and DNS-pinned, no-redirect, no-proxy HTTPS client. Only the explicit
/// loopback HTTP fixture may disable SSRF protection. A malformed response
/// cannot authorize peers or a restart, even if its HTTP status is successful.
#[allow(clippy::too_many_arguments)]
pub async fn announce_seed_with_policy(
    http: &Client,
    params: &AnnounceParams,
    policy_cfg: &BtNativeConfig,
    timeout: Duration,
    ssrf_mitigation: bool,
    bind_interface: Option<&str>,
    proxy_url: Option<&str>,
    user_agent: &str,
) -> Result<AnnounceOutcome> {
    announce_with_mode(
        http,
        params,
        policy_cfg,
        timeout,
        ssrf_mitigation,
        bind_interface,
        proxy_url,
        user_agent,
        true,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn announce_with_mode(
    http: &Client,
    params: &AnnounceParams,
    policy_cfg: &BtNativeConfig,
    timeout: Duration,
    ssrf_mitigation: bool,
    bind_interface: Option<&str>,
    proxy_url: Option<&str>,
    user_agent: &str,
    strict_seed: bool,
) -> Result<AnnounceOutcome> {
    if strict_seed {
        seed::check_request(params, ssrf_mitigation, proxy_url)?;
    }
    let mut effective_cfg = policy_cfg.clone();
    effective_cfg.ssrf_mitigation = ssrf_mitigation;
    for tracker in &params.approved_private_trackers {
        if !effective_cfg
            .approved_private_trackers
            .iter()
            .any(|a| a.eq_ignore_ascii_case(tracker))
        {
            effective_cfg
                .approved_private_trackers
                .push(tracker.clone());
        }
    }
    crate::policy::check_tracker_url_policy(&params.announce_url, &effective_cfg)?;
    if crate::PUBLIC_DISCOVERY_COMPILED
        && (params.is_private
            || crate::policy::looks_like_private_tracker_url(&params.announce_url))
    {
        return Err(MonarrError::Policy(
            "private torrent/tracker hard-blocked: binary compiled with bt-public-discovery (benchmark-only)"
                .to_string(),
        ));
    }
    let parsed =
        crate::net_guard::validate_tracker_url(params.announce_url.trim(), ssrf_mitigation)?;
    match parsed.scheme() {
        "udp" => {
            match announce_udp(params, timeout, ssrf_mitigation, bind_interface, proxy_url).await {
                Ok(resp) => Ok(AnnounceOutcome::Ok(resp)),
                Err(MonarrError::Transfer { message, .. })
                    if message.starts_with("udp tracker ") && message.contains(" error: ") =>
                {
                    let retry = classify_fatal_failure_reason(&message, None);
                    Ok(AnnounceOutcome::Failure(TrackerFailure {
                        reason: message,
                        retry,
                        http_status: None,
                        tracker_directed: false,
                    }))
                }
                Err(e) => Err(e),
            }
        }
        "http" | "https" => {
            announce_http(
                http,
                params,
                &effective_cfg,
                timeout,
                ssrf_mitigation,
                bind_interface,
                proxy_url,
                user_agent,
                strict_seed,
            )
            .await
        }
        _ => Err(MonarrError::Transfer {
            backend: "native_bt".into(),
            message: format!(
                "unsupported tracker scheme: {}",
                redact_url_secrets(&params.announce_url)
            ),
        }),
    }
}

pub const MAX_TRACKER_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_SCRAPE_RESPONSE_BYTES: usize = 256 * 1024;
pub const SCRAPE_TIMEOUT_MAX: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ScrapeStats {
    pub tracker_host: String,
    pub complete: u32,
    pub downloaded: u32,
    pub incomplete: u32,
    pub scraped_at: DateTime<Utc>,
}

/// Derive a BEP-48 HTTP/HTTPS scrape URL from an announce URL by replacing the
/// `announce*` prefix of the final path segment with `scrape*`, preserving query parameters.
/// Returns `None` for non-HTTP(S) schemes or non-conforming paths.
pub fn derive_http_scrape_url(announce_url: &str) -> Option<String> {
    let mut parsed = url::Url::parse(announce_url.trim()).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    parsed.host_str()?;
    let path = parsed.path().to_string();
    let slash_idx = path.rfind('/')?;
    let (prefix, last_seg) = path.split_at(slash_idx + 1);
    let rest = last_seg.strip_prefix("announce")?;
    parsed.set_path(&format!("{prefix}scrape{rest}"));
    parsed.set_fragment(None);
    Some(parsed.to_string())
}

/// BEP-15 UDP connection_id cache TTL (60s per spec).
const UDP_CONN_ID_TTL: Duration = Duration::from_secs(60);
const UDP_CONN_ID_CACHE_CAP: usize = 512;

fn udp_conn_id_cache() -> &'static Mutex<HashMap<SocketAddr, (u64, Instant)>> {
    static CACHE: OnceLock<Mutex<HashMap<SocketAddr, (u64, Instant)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn lookup_cached_udp_conn_id(target: SocketAddr, now: Instant) -> Option<u64> {
    let mut g = udp_conn_id_cache().lock().ok()?;
    if let Some(&(conn_id, ts)) = g.get(&target) {
        if now.saturating_duration_since(ts) < UDP_CONN_ID_TTL {
            return Some(conn_id);
        }
        g.remove(&target);
    }
    None
}

fn store_cached_udp_conn_id(target: SocketAddr, conn_id: u64, now: Instant) {
    if let Ok(mut g) = udp_conn_id_cache().lock() {
        if g.len() >= UDP_CONN_ID_CACHE_CAP && !g.contains_key(&target) {
            g.retain(|_, (_, ts)| now.saturating_duration_since(*ts) < UDP_CONN_ID_TTL);
            if g.len() >= UDP_CONN_ID_CACHE_CAP {
                if let Some(oldest) = g
                    .iter()
                    .min_by_key(|(_, (_, ts))| *ts)
                    .map(|(&addr, _)| addr)
                {
                    g.remove(&oldest);
                }
            }
        }
        g.insert(target, (conn_id, now));
    }
}

fn evict_cached_udp_conn_id(target: SocketAddr) {
    if let Ok(mut g) = udp_conn_id_cache().lock() {
        g.remove(&target);
    }
}

/// Shuffle URLs within each BEP-12 tier while preserving tier precedence order.
pub fn shuffle_bep12_tiers(tiers: &[Vec<String>]) -> Vec<Vec<String>> {
    let mut rng = rand::rng();
    shuffle_bep12_tiers_with_rng(tiers, &mut rng)
}

/// Deterministic RNG variant of `shuffle_bep12_tiers`.
pub fn shuffle_bep12_tiers_with_rng(tiers: &[Vec<String>], rng: &mut impl Rng) -> Vec<Vec<String>> {
    let mut out = Vec::with_capacity(tiers.len());
    for tier in tiers {
        let mut cloned: Vec<String> = tier
            .iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        if cloned.len() > 1 {
            cloned.shuffle(rng);
        }
        if !cloned.is_empty() {
            out.push(cloned);
        }
    }
    out
}

/// Parse HTTP `Retry-After` header (delta-seconds or RFC 2822 HTTP-date) clamped to `60..=86400`.
pub fn parse_retry_after_secs(val: &str) -> Option<u64> {
    let trimmed = val.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(secs) = trimmed.parse::<u64>() {
        return Some(secs.clamp(60, 86_400));
    }
    if let Ok(dt) = chrono::DateTime::parse_from_rfc2822(trimmed) {
        let delta = (dt.with_timezone(&Utc) - Utc::now()).num_seconds().max(0) as u64;
        return Some(delta.clamp(60, 86_400));
    }
    None
}

pub(crate) fn udp_bind_addr_for_target(target: SocketAddr) -> &'static str {
    match target {
        SocketAddr::V4(_) => "0.0.0.0:0",
        SocketAddr::V6(_) => "[::]:0",
    }
}

async fn read_http_body_capped(mut resp: reqwest::Response, max_bytes: usize) -> Result<Vec<u8>> {
    if let Some(len) = resp.content_length() {
        if len > max_bytes as u64 {
            return Err(MonarrError::Transfer {
                backend: "native_bt".into(),
                message: format!("tracker announce response exceeds {max_bytes} bytes limit"),
            });
        }
    }
    let initial_cap = resp
        .content_length()
        .and_then(|l| usize::try_from(l).ok())
        .map(|l| l.min(max_bytes))
        .unwrap_or(0);
    let mut raw = Vec::with_capacity(initial_cap);
    while let Some(chunk) = resp.chunk().await.map_err(|e| MonarrError::Transfer {
        backend: "native_bt".into(),
        message: redact_error_urls(&e.without_url().to_string()),
    })? {
        if raw.len().saturating_add(chunk.len()) > max_bytes {
            return Err(MonarrError::Transfer {
                backend: "native_bt".into(),
                message: format!("tracker announce response exceeds {max_bytes} bytes limit"),
            });
        }
        raw.extend_from_slice(&chunk);
    }
    Ok(raw)
}

async fn resolve_connected_is_v6(announce_url: &str) -> Option<bool> {
    let parsed = url::Url::parse(announce_url).ok()?;
    let port = parsed.port_or_known_default().unwrap_or(80);
    match parsed.host()? {
        url::Host::Ipv4(_) => Some(false),
        url::Host::Ipv6(_) => Some(true),
        url::Host::Domain(dom) => {
            let addrs: Vec<SocketAddr> = tokio::net::lookup_host((dom, port)).await.ok()?.collect();
            if addrs.is_empty() {
                None
            } else if addrs.iter().any(SocketAddr::is_ipv4) {
                Some(false)
            } else {
                Some(true)
            }
        }
    }
}

fn classify_http_error_outcome(
    announce_url: &str,
    status_code: u16,
    raw_body: &[u8],
    retry_after_secs: Option<u64>,
) -> AnnounceOutcome {
    if let Ok(AnnounceOutcome::Failure(mut fail)) =
        parse_http_announce_outcome(raw_body, Some(status_code))
    {
        if !fail.tracker_directed {
            if let Some(secs) = retry_after_secs {
                fail.retry = TrackerRetryDirective::AfterSecs(secs);
                fail.tracker_directed = true;
            }
        }
        return AnnounceOutcome::Failure(fail);
    }
    let (retry, tracker_directed) = match retry_after_secs {
        Some(secs) => (TrackerRetryDirective::AfterSecs(secs), true),
        None => (classify_fatal_failure_reason("", Some(status_code)), false),
    };
    AnnounceOutcome::Failure(TrackerFailure {
        reason: format!(
            "tracker HTTP {status_code} ({})",
            redact_url_secrets(announce_url)
        ),
        retry,
        http_status: Some(status_code),
        tracker_directed,
    })
}

#[allow(clippy::too_many_arguments)]
async fn announce_http(
    http: &Client,
    params: &AnnounceParams,
    policy_cfg: &BtNativeConfig,
    timeout: Duration,
    _ssrf_mitigation: bool,
    bind_interface: Option<&str>,
    proxy_url: Option<&str>,
    user_agent: &str,
    strict_seed: bool,
) -> Result<AnnounceOutcome> {
    let encoded_hash = percent_encode(&params.info_hash, RFC3986_UNRESERVED).to_string();
    let encoded_peer = percent_encode(&params.peer_id, RFC3986_UNRESERVED).to_string();

    let base_url = params.announce_url.trim();
    let sep = if base_url.contains('?') { "&" } else { "?" };
    let mut url = format!(
        "{base_url}{sep}info_hash={encoded_hash}&peer_id={encoded_peer}&port={}&uploaded={}&downloaded={}&left={}&corrupt={}&compact=1&no_peer_id=1&numwant={}",
        params.port, params.uploaded, params.downloaded, params.left, params.corrupt, params.numwant
    );
    if let Some(ref key) = params.key {
        url.push_str("&key=");
        url.push_str(key);
    }
    if let Some(ref tid) = params.tracker_id {
        if !tid.is_empty() {
            url.push_str("&trackerid=");
            url.push_str(&percent_encode(tid, RFC3986_UNRESERVED).to_string());
        }
    }
    if let Some(ev) = params.event.as_str() {
        url.push_str("&event=");
        url.push_str(ev);
    }
    match params.encryption_mode {
        EncryptionMode::Disabled => {}
        EncryptionMode::Prefer | EncryptionMode::Allow => {
            url.push_str("&supportcrypto=1");
        }
        EncryptionMode::Require => {
            url.push_str("&supportcrypto=1&requirecrypto=1");
        }
    }
    if params.announce_dual_stack_ip && crate::net_guard::non_empty_opt(proxy_url).is_none() {
        if let Some(connected_is_v6) = resolve_connected_is_v6(base_url).await {
            if let Some(hint_ip) = crate::net_guard::probe_complementary_global_ip(
                connected_is_v6,
                &params.listen_addr,
                bind_interface,
                proxy_url,
                params.announce_ipv4,
                params.announce_ipv6,
            ) {
                match hint_ip {
                    IpAddr::V6(v6) => {
                        let s = v6.to_string();
                        url.push_str("&ipv6=");
                        url.push_str(&percent_encode(s.as_bytes(), RFC3986_UNRESERVED).to_string());
                    }
                    IpAddr::V4(v4) => {
                        url.push_str("&ipv4=");
                        url.push_str(&v4.to_string());
                    }
                }
            }
        }
    }

    if let Some(proxy) = crate::net_guard::non_empty_opt(proxy_url) {
        if crate::net_guard::is_socks5_proxy(proxy) {
            let resp = crate::net_guard::http_get_via_socks5_with_headers_and_cfg(
                proxy,
                &url,
                user_agent,
                timeout,
                bind_interface,
                policy_cfg,
                MAX_TRACKER_RESPONSE_BYTES,
            )
            .await?;
            let status = resp.status;
            let raw = resp.body;
            if !(200..300).contains(&status) {
                let retry_after_secs = if matches!(status, 429 | 503) {
                    resp.retry_after_secs.map(|s| s.clamp(60, 86_400))
                } else {
                    None
                };
                return Ok(classify_http_error_outcome(
                    &params.announce_url,
                    status,
                    &raw,
                    retry_after_secs,
                ));
            }
            return parse_http_announce_outcome(&raw, Some(status));
        }
    }

    let resp = http
        .get(&url)
        .timeout(timeout)
        .send()
        .await
        .map_err(|e| MonarrError::Transfer {
            backend: "native_bt".into(),
            message: format!(
                "tracker announce failed ({}): {}",
                redact_url_secrets(&params.announce_url),
                redact_error_urls(&e.without_url().to_string()),
            ),
        })?;

    crate::policy::check_tracker_url_policy(resp.url().as_str(), policy_cfg)?;

    if strict_seed {
        return Ok(seed::response(resp, params.event).await);
    }

    let status = resp.status();
    if !status.is_success() {
        let status_code = status.as_u16();
        let retry_after_secs = if matches!(status_code, 429 | 503) {
            resp.headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .and_then(parse_retry_after_secs)
        } else {
            None
        };
        let raw = read_http_body_capped(resp, MAX_TRACKER_RESPONSE_BYTES)
            .await
            .unwrap_or_default();
        return Ok(classify_http_error_outcome(
            &params.announce_url,
            status_code,
            &raw,
            retry_after_secs,
        ));
    }

    let raw = read_http_body_capped(resp, MAX_TRACKER_RESPONSE_BYTES).await?;
    parse_http_announce_outcome(&raw, Some(status.as_u16()))
}

/// Decode BEP-23 compact IPv4 peers (6 bytes per peer: 4-byte IPv4 + 2-byte big-endian port).
/// Safely ignores any truncated trailing bytes without panicking.
pub fn parse_compact_peers_v4(compact: &[u8]) -> Vec<SocketAddr> {
    let mut peers = Vec::with_capacity(compact.len() / 6);
    for chunk in compact.as_chunks::<6>().0 {
        let ip = Ipv4Addr::new(chunk[0], chunk[1], chunk[2], chunk[3]);
        let port = u16::from_be_bytes([chunk[4], chunk[5]]);
        if port > 0 && !ip.is_unspecified() {
            peers.push(SocketAddr::new(IpAddr::V4(ip), port));
        }
    }
    peers
}

/// Decode BEP-7 / BEP-23 compact IPv6 peers (18 bytes per peer: 16-byte big-endian IPv6 + 2-byte big-endian port).
/// Safely ignores any truncated trailing bytes without panicking.
pub fn parse_compact_peers_v6(compact: &[u8]) -> Vec<SocketAddr> {
    let mut peers = Vec::with_capacity(compact.len() / 18);
    for chunk in compact.as_chunks::<18>().0 {
        let mut octets = [0u8; 16];
        octets.copy_from_slice(&chunk[..16]);
        let ip = Ipv6Addr::from(octets);
        let port = u16::from_be_bytes([chunk[16], chunk[17]]);
        if port > 0 && !ip.is_unspecified() {
            peers.push(SocketAddr::new(IpAddr::V6(ip), port));
        }
    }
    peers
}

pub fn classify_fatal_failure_reason(
    reason: &str,
    http_status: Option<u16>,
) -> TrackerRetryDirective {
    let lower = reason.to_ascii_lowercase();
    const FATAL_PATTERNS: &[&str] = &[
        "unregistered torrent",
        "torrent not registered",
        "torrent not found",
        "torrent has been deleted",
        "torrent deleted",
        "torrent banned",
        "invalid passkey",
        "passkey not found",
        "not authorized",
        "client is not on the whitelist",
        "client not whitelisted",
        "banned client",
        "account disabled",
    ];
    if FATAL_PATTERNS.iter().any(|p| lower.contains(p)) {
        return TrackerRetryDirective::Never;
    }
    // Only `410 Gone` is unambiguous. 401/403/404 are routinely produced by CDN/WAF
    // challenges and maintenance pages in front of a healthy tracker; going silent on those
    // would stop reporting seed time on torrents that are still registered.
    if http_status == Some(410) {
        return TrackerRetryDirective::Never;
    }
    TrackerRetryDirective::Backoff
}

pub fn parse_http_announce_response(raw: &[u8]) -> Result<AnnounceResponse> {
    match parse_http_announce_outcome(raw, None)? {
        AnnounceOutcome::Ok(resp) => Ok(resp),
        AnnounceOutcome::Failure(fail) => Err(MonarrError::Transfer {
            backend: "native_bt".into(),
            message: format!("tracker failure: {}", fail.reason),
        }),
    }
}

pub fn parse_http_announce_outcome(
    raw: &[u8],
    http_status: Option<u16>,
) -> Result<AnnounceOutcome> {
    let val = decode(raw)?;
    decoded_http_announce(&val, http_status)
}

fn decoded_http_announce(val: &BencodeValue, http_status: Option<u16>) -> Result<AnnounceOutcome> {
    if !matches!(val, BencodeValue::Dict(_)) {
        return Err(MonarrError::Parse(
            "tracker announce response is not a bencode dict".into(),
        ));
    }
    if let Some(failure) = val
        .dict_get("failure reason")
        .and_then(BencodeValue::as_str)
    {
        let (retry, tracker_directed) = match val.dict_get("retry in") {
            Some(BencodeValue::Int(mins)) if *mins > 0 => {
                // BEP-31 specifies `retry in` integer values in minutes.
                let secs = (*mins as u64).saturating_mul(60).clamp(60, 7 * 86_400);
                (TrackerRetryDirective::AfterSecs(secs), true)
            }
            Some(BencodeValue::Bytes(b)) if b.eq_ignore_ascii_case(b"never") => {
                (TrackerRetryDirective::Never, true)
            }
            _ => (classify_fatal_failure_reason(failure, http_status), false),
        };
        return Ok(AnnounceOutcome::Failure(TrackerFailure {
            reason: failure.to_string(),
            retry,
            http_status,
            tracker_directed,
        }));
    }

    let interval = val
        .dict_get("interval")
        .and_then(BencodeValue::as_int)
        .and_then(|v| u64::try_from(v).ok())
        .unwrap_or(1800);
    let min_interval = val
        .dict_get("min interval")
        .and_then(BencodeValue::as_int)
        .and_then(|v| u64::try_from(v).ok());
    let complete = val
        .dict_get("complete")
        .and_then(BencodeValue::as_int)
        .and_then(|v| u32::try_from(v).ok());
    let incomplete = val
        .dict_get("incomplete")
        .and_then(BencodeValue::as_int)
        .and_then(|v| u32::try_from(v).ok());
    let warning_message = val
        .dict_get("warning message")
        .and_then(BencodeValue::as_str)
        .map(ToOwned::to_owned);
    let tracker_id = val
        .dict_get("tracker id")
        .and_then(BencodeValue::as_bytes)
        .filter(|b| !b.is_empty())
        .map(ToOwned::to_owned);

    let mut peers = Vec::new();
    if let Some(p) = val.dict_get("peers") {
        match p {
            BencodeValue::Bytes(compact) => {
                peers.extend(parse_compact_peers_v4(compact));
            }
            BencodeValue::List(list) => {
                for item in list {
                    if let (Some(ip_s), Some(port)) = (
                        item.dict_get("ip").and_then(BencodeValue::as_str),
                        item.dict_get("port")
                            .and_then(BencodeValue::as_int)
                            .and_then(|v| u16::try_from(v).ok()),
                    ) {
                        if let Ok(ip) = ip_s.parse::<IpAddr>() {
                            if port > 0 && !ip.is_unspecified() {
                                peers.push(SocketAddr::new(ip, port));
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
    if let Some(compact6) = val.dict_get("peers6").and_then(BencodeValue::as_bytes) {
        peers.extend(parse_compact_peers_v6(compact6));
    }

    Ok(AnnounceOutcome::Ok(AnnounceResponse {
        interval,
        min_interval,
        complete,
        incomplete,
        peers,
        warning_message,
        tracker_id,
    }))
}

fn parse_udp_error_packet(buf: &[u8], expected_tx: u32) -> Option<String> {
    if buf.len() < 8 {
        return None;
    }
    let action = u32::from_be_bytes(buf[0..4].try_into().ok()?);
    let tx = u32::from_be_bytes(buf[4..8].try_into().ok()?);
    if action == 3 && tx == expected_tx {
        let msg = String::from_utf8_lossy(&buf[8..]).trim().to_string();
        Some(if msg.is_empty() {
            "tracker returned unspecified BEP-15 error".to_string()
        } else {
            msg
        })
    } else {
        None
    }
}

async fn udp_send_recv_with_retry(
    sock: &UdpSocket,
    req: &[u8],
    expected_tx: u32,
    timeout: Duration,
    phase: &str,
) -> Result<Vec<u8>> {
    const MAX_ATTEMPTS: usize = 3;
    let total_budget = timeout.max(Duration::from_millis(50));
    let overall_deadline = tokio::time::Instant::now() + total_budget;
    let mut resp_buf = [0u8; 8192];

    for attempt in 0..MAX_ATTEMPTS {
        let now = tokio::time::Instant::now();
        if now >= overall_deadline {
            break;
        }
        sock.send(req).await?;
        let remaining = overall_deadline.saturating_duration_since(now);
        let attempt_budget = if attempt + 1 == MAX_ATTEMPTS {
            remaining
        } else {
            (total_budget / MAX_ATTEMPTS as u32)
                .max(Duration::from_millis(50))
                .min(remaining)
        };
        let attempt_deadline = now + attempt_budget;

        loop {
            let cur = tokio::time::Instant::now();
            if cur >= attempt_deadline {
                break;
            }
            let wait_for = attempt_deadline.saturating_duration_since(cur);
            match tokio::time::timeout(wait_for, sock.recv(&mut resp_buf)).await {
                Ok(Ok(n)) => {
                    if n < 8 {
                        continue;
                    }
                    if let Some(err_msg) = parse_udp_error_packet(&resp_buf[..n], expected_tx) {
                        return Err(MonarrError::Transfer {
                            backend: "native_bt".into(),
                            message: format!("udp tracker {phase} error: {err_msg}"),
                        });
                    }
                    let resp_tx = u32::from_be_bytes(resp_buf[4..8].try_into().unwrap_or([0; 4]));
                    if resp_tx != expected_tx {
                        continue;
                    }
                    return Ok(resp_buf[..n].to_vec());
                }
                Ok(Err(e)) => return Err(e.into()),
                Err(_) => break,
            }
        }
    }

    Err(MonarrError::Transfer {
        backend: "native_bt".into(),
        message: format!("udp tracker {phase} timed out after {MAX_ATTEMPTS} attempts"),
    })
}

async fn fetch_udp_conn_id(sock: &UdpSocket, target: SocketAddr, timeout: Duration) -> Result<u64> {
    let tx_id: u32 = rand::rng().random();
    let mut connect_req = [0u8; 16];
    connect_req[0..8].copy_from_slice(&0x417_2710_1980u64.to_be_bytes());
    connect_req[8..12].copy_from_slice(&0u32.to_be_bytes()); // action = connect
    connect_req[12..16].copy_from_slice(&tx_id.to_be_bytes());

    let conn_resp = udp_send_recv_with_retry(sock, &connect_req, tx_id, timeout, "connect").await?;
    if conn_resp.len() < 16 {
        return Err(MonarrError::Transfer {
            backend: "native_bt".into(),
            message: "udp connect response too short".into(),
        });
    }
    let resp_action = u32::from_be_bytes(conn_resp[0..4].try_into().unwrap_or([0; 4]));
    let resp_tx = u32::from_be_bytes(conn_resp[4..8].try_into().unwrap_or([0; 4]));
    if resp_action != 0 || resp_tx != tx_id {
        return Err(MonarrError::Transfer {
            backend: "native_bt".into(),
            message: "udp connect action/tx mismatch".into(),
        });
    }
    let cid = u64::from_be_bytes(conn_resp[8..16].try_into().unwrap_or([0; 8]));
    store_cached_udp_conn_id(target, cid, Instant::now());
    Ok(cid)
}

async fn connect_udp_tracker_socket(
    announce_url: &str,
    ssrf_mitigation: bool,
    bind_interface: Option<&str>,
    proxy_url: Option<&str>,
    op_name: &str,
) -> Result<(UdpSocket, SocketAddr, String)> {
    if crate::net_guard::non_empty_opt(proxy_url).is_some() {
        return Err(MonarrError::Policy(format!(
            "UDP tracker {op_name} blocked while proxy_url kill-switch is active"
        )));
    }
    let parsed = crate::net_guard::validate_tracker_url(announce_url, ssrf_mitigation)?;
    let host = parsed
        .host_str()
        .map(|h| h.trim_end_matches('.').to_ascii_lowercase())
        .ok_or_else(|| MonarrError::Transfer {
            backend: "native_bt".into(),
            message: "udp tracker missing host".into(),
        })?;
    let port = parsed.port().unwrap_or(80);
    let targets: Vec<SocketAddr> = match parsed.host() {
        Some(url::Host::Ipv4(ip)) => vec![SocketAddr::new(IpAddr::V4(ip), port)],
        Some(url::Host::Ipv6(ip)) => vec![SocketAddr::new(IpAddr::V6(ip), port)],
        Some(url::Host::Domain(dom)) => tokio::net::lookup_host((dom, port)).await?.collect(),
        None => {
            return Err(MonarrError::Transfer {
                backend: "native_bt".into(),
                message: "udp tracker missing host".into(),
            });
        }
    };
    let targets = crate::net_guard::validate_resolved_tracker_addrs(&targets, ssrf_mitigation)?;
    let mut connected: Option<(UdpSocket, SocketAddr)> = None;
    let mut last_err: Option<std::io::Error> = None;
    for target in targets {
        let bind_addr: SocketAddr = udp_bind_addr_for_target(target)
            .parse()
            .expect("valid udp bind addr");
        match crate::net_guard::bind_udp_socket_async(bind_addr, bind_interface).await {
            Ok(s) => match s.connect(target).await {
                Ok(()) => {
                    connected = Some((s, target));
                    break;
                }
                Err(e) => last_err = Some(e),
            },
            Err(e) => {
                if crate::net_guard::non_empty_opt(bind_interface).is_some() {
                    return Err(e);
                }
                last_err = Some(std::io::Error::other(e.to_string()));
            }
        }
    }
    let (sock, target_addr) = match connected {
        Some(pair) => pair,
        None => {
            return Err(last_err
                .unwrap_or_else(|| {
                    std::io::Error::new(std::io::ErrorKind::AddrNotAvailable, "udp connect failed")
                })
                .into());
        }
    };
    Ok((sock, target_addr, host))
}

async fn udp_execute_with_conn_cache(
    sock: &UdpSocket,
    target_addr: SocketAddr,
    timeout: Duration,
    phase: &str,
    build_req: impl Fn(u64, u32) -> Vec<u8>,
) -> Result<(u32, Vec<u8>)> {
    let cached_cid = lookup_cached_udp_conn_id(target_addr, Instant::now());
    let (conn_id, used_cache) = match cached_cid {
        Some(cid) => (cid, true),
        None => (fetch_udp_conn_id(sock, target_addr, timeout).await?, false),
    };

    let mut tx_id: u32 = rand::rng().random();
    let req = build_req(conn_id, tx_id);
    let resp = match udp_send_recv_with_retry(sock, &req, tx_id, timeout, phase).await {
        Ok(resp) => resp,
        Err(_) if used_cache => {
            // Cached connection_id may have been evicted on tracker restart; reconnect once.
            evict_cached_udp_conn_id(target_addr);
            let fresh_cid = fetch_udp_conn_id(sock, target_addr, timeout).await?;
            tx_id = rand::rng().random();
            let retry_req = build_req(fresh_cid, tx_id);
            udp_send_recv_with_retry(sock, &retry_req, tx_id, timeout, phase).await?
        }
        Err(e) => return Err(e),
    };
    Ok((tx_id, resp))
}

/// BEP-15 UDP tracker announce (connect -> announce) with bounded retransmit retries.
async fn announce_udp(
    params: &AnnounceParams,
    timeout: Duration,
    ssrf_mitigation: bool,
    bind_interface: Option<&str>,
    proxy_url: Option<&str>,
) -> Result<AnnounceResponse> {
    let (sock, target_addr, _) = connect_udp_tracker_socket(
        &params.announce_url,
        ssrf_mitigation,
        bind_interface,
        proxy_url,
        "announce",
    )
    .await?;

    let key: u32 = params
        .key
        .as_deref()
        .and_then(|s| u32::from_str_radix(s, 16).ok())
        .unwrap_or_else(|| rand::rng().random());

    let (tx_id2, ann_resp) = udp_execute_with_conn_cache(
        &sock,
        target_addr,
        timeout,
        "announce",
        |conn_id, tx_id2| {
            let mut ann_req = vec![0u8; 98];
            ann_req[0..8].copy_from_slice(&conn_id.to_be_bytes());
            ann_req[8..12].copy_from_slice(&1u32.to_be_bytes()); // action = announce
            ann_req[12..16].copy_from_slice(&tx_id2.to_be_bytes());
            ann_req[16..36].copy_from_slice(&params.info_hash);
            ann_req[36..56].copy_from_slice(&params.peer_id);
            ann_req[56..64].copy_from_slice(&params.downloaded.to_be_bytes());
            ann_req[64..72].copy_from_slice(&params.left.to_be_bytes());
            ann_req[72..80].copy_from_slice(&params.uploaded.to_be_bytes());
            ann_req[80..84].copy_from_slice(&params.event.udp_code().to_be_bytes());
            ann_req[84..88].copy_from_slice(&0u32.to_be_bytes()); // IP = default
            ann_req[88..92].copy_from_slice(&key.to_be_bytes());
            ann_req[92..96].copy_from_slice(&(params.numwant as i32).to_be_bytes());
            ann_req[96..98].copy_from_slice(&params.port.to_be_bytes());
            ann_req
        },
    )
    .await?;
    if ann_resp.len() < 20 {
        return Err(MonarrError::Transfer {
            backend: "native_bt".into(),
            message: "udp announce response too short".into(),
        });
    }
    let a2 = u32::from_be_bytes(ann_resp[0..4].try_into().unwrap_or([0; 4]));
    let tx2 = u32::from_be_bytes(ann_resp[4..8].try_into().unwrap_or([0; 4]));
    if a2 != 1 || tx2 != tx_id2 {
        return Err(MonarrError::Transfer {
            backend: "native_bt".into(),
            message: "udp announce response error".into(),
        });
    }
    let interval = u32::from_be_bytes(ann_resp[8..12].try_into().unwrap_or([0; 4])) as u64;
    let incomplete = u32::from_be_bytes(ann_resp[12..16].try_into().unwrap_or([0; 4]));
    let complete = u32::from_be_bytes(ann_resp[16..20].try_into().unwrap_or([0; 4]));

    let mut peers = Vec::new();
    if target_addr.is_ipv6() {
        peers.extend(parse_compact_peers_v6(&ann_resp[20..]));
    } else {
        peers.extend(parse_compact_peers_v4(&ann_resp[20..]));
    }

    Ok(AnnounceResponse {
        interval,
        min_interval: None,
        complete: Some(complete),
        incomplete: Some(incomplete),
        peers,
        warning_message: None,
        tracker_id: None,
    })
}

fn check_scrape_quarantine(url: &str, is_private: bool) -> Result<()> {
    if crate::PUBLIC_DISCOVERY_COMPILED
        && (is_private || crate::policy::looks_like_private_tracker_url(url))
    {
        return Err(MonarrError::Policy(
            "private torrent/tracker hard-blocked: binary compiled with bt-public-discovery (benchmark-only)"
                .to_string(),
        ));
    }
    Ok(())
}

fn extract_bencoded_failure_reason(raw: &[u8]) -> Option<String> {
    let val = decode(raw).ok()?;
    val.dict_get("failure reason")
        .and_then(BencodeValue::as_str)
        .map(ToOwned::to_owned)
}

pub fn parse_http_scrape_response(
    raw: &[u8],
    info_hash: &[u8; 20],
    tracker_host: &str,
    scrape_url: &str,
) -> Result<ScrapeStats> {
    let val = decode(raw)?;
    if !matches!(val, BencodeValue::Dict(_)) {
        return Err(MonarrError::Parse(
            "tracker scrape response is not a bencode dict".into(),
        ));
    }
    if let Some(failure) = val
        .dict_get("failure reason")
        .and_then(BencodeValue::as_str)
    {
        return Err(MonarrError::Transfer {
            backend: "native_bt".into(),
            message: format!(
                "tracker scrape failure ({}): {}",
                redact_url_secrets(scrape_url),
                redact_error_urls(failure)
            ),
        });
    }
    let files = val
        .dict_get("files")
        .and_then(BencodeValue::as_dict)
        .ok_or_else(|| {
            MonarrError::Parse("tracker scrape response missing 'files' dictionary".into())
        })?;
    let entry = files
        .get(info_hash.as_slice())
        .and_then(BencodeValue::as_dict)
        .ok_or_else(|| MonarrError::Transfer {
            backend: "native_bt".into(),
            message: format!(
                "tracker scrape response missing info_hash entry ({})",
                redact_url_secrets(scrape_url)
            ),
        })?;
    let read_count = |key: &[u8]| -> u32 {
        entry
            .get(key)
            .and_then(BencodeValue::as_int)
            .map(|v| v.clamp(0, u32::MAX as i64) as u32)
            .unwrap_or(0)
    };
    Ok(ScrapeStats {
        tracker_host: tracker_host.to_string(),
        complete: read_count(b"complete"),
        downloaded: read_count(b"downloaded"),
        incomplete: read_count(b"incomplete"),
        scraped_at: Utc::now(),
    })
}

/// BEP-48 HTTP/HTTPS tracker scrape reusing `net_guard` SSRF, proxy/SOCKS5h, and tracker policy checks.
pub async fn scrape_http(
    http: &Client,
    scrape_url: &str,
    info_hash: [u8; 20],
    is_private: bool,
    cfg: &BtNativeConfig,
    timeout: Duration,
) -> Result<ScrapeStats> {
    crate::policy::check_tracker_url_policy(scrape_url, cfg)?;
    check_scrape_quarantine(scrape_url, is_private)?;
    let parsed = crate::net_guard::validate_tracker_url(scrape_url, cfg.ssrf_mitigation)?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(MonarrError::Transfer {
            backend: "native_bt".into(),
            message: format!(
                "unsupported HTTP scrape scheme ({})",
                redact_url_secrets(scrape_url)
            ),
        });
    }
    let tracker_host = parsed
        .host_str()
        .map(|h| h.trim_end_matches('.').to_ascii_lowercase())
        .unwrap_or_else(|| "unknown".to_string());

    let encoded_hash = percent_encode(&info_hash, RFC3986_UNRESERVED).to_string();
    let sep = if scrape_url.ends_with('?') || scrape_url.ends_with('&') {
        ""
    } else if scrape_url.contains('?') {
        "&"
    } else {
        "?"
    };
    let full_url = format!("{scrape_url}{sep}info_hash={encoded_hash}");
    let effective_timeout = timeout
        .min(SCRAPE_TIMEOUT_MAX)
        .max(Duration::from_millis(50));

    if let Some(proxy) = crate::net_guard::non_empty_opt(cfg.proxy_url.as_deref()) {
        if crate::net_guard::is_socks5_proxy(proxy) {
            let (status, raw) = crate::net_guard::http_get_via_socks5_with_cfg(
                proxy,
                &full_url,
                &cfg.user_agent,
                effective_timeout,
                cfg.bind_interface.as_deref(),
                cfg,
                MAX_SCRAPE_RESPONSE_BYTES,
            )
            .await
            .map_err(|e| match e {
                MonarrError::Policy(_) => e,
                other => MonarrError::Transfer {
                    backend: "native_bt".into(),
                    message: format!(
                        "tracker scrape failed ({}): {}",
                        redact_url_secrets(scrape_url),
                        redact_error_urls(&other.to_string())
                    ),
                },
            })?;
            if !(200..300).contains(&status) {
                if let Some(failure) = extract_bencoded_failure_reason(&raw) {
                    return Err(MonarrError::Transfer {
                        backend: "native_bt".into(),
                        message: format!(
                            "tracker scrape failure ({}): {}",
                            redact_url_secrets(scrape_url),
                            redact_error_urls(&failure)
                        ),
                    });
                }
                return Err(MonarrError::Transfer {
                    backend: "native_bt".into(),
                    message: format!(
                        "tracker scrape HTTP {status} ({})",
                        redact_url_secrets(scrape_url)
                    ),
                });
            }
            return parse_http_scrape_response(&raw, &info_hash, &tracker_host, scrape_url);
        }
    }

    let resp = http
        .get(&full_url)
        .timeout(effective_timeout)
        .send()
        .await
        .map_err(|e| MonarrError::Transfer {
            backend: "native_bt".into(),
            message: format!(
                "tracker scrape failed ({}): {}",
                redact_url_secrets(scrape_url),
                redact_error_urls(&e.without_url().to_string()),
            ),
        })?;

    let final_url = resp.url().as_str().to_string();
    crate::policy::check_tracker_url_policy(&final_url, cfg)?;
    check_scrape_quarantine(&final_url, is_private)?;
    let final_parsed = crate::net_guard::validate_tracker_url(&final_url, cfg.ssrf_mitigation)?;
    let final_host = final_parsed
        .host_str()
        .map(|h| h.trim_end_matches('.').to_ascii_lowercase())
        .unwrap_or(tracker_host);

    let status = resp.status();
    if !status.is_success() {
        let raw = read_http_body_capped(resp, MAX_SCRAPE_RESPONSE_BYTES)
            .await
            .unwrap_or_default();
        if let Some(failure) = extract_bencoded_failure_reason(&raw) {
            return Err(MonarrError::Transfer {
                backend: "native_bt".into(),
                message: format!(
                    "tracker scrape failure ({}): {}",
                    redact_url_secrets(&final_url),
                    redact_error_urls(&failure)
                ),
            });
        }
        return Err(MonarrError::Transfer {
            backend: "native_bt".into(),
            message: format!(
                "tracker scrape HTTP {status} ({})",
                redact_url_secrets(&final_url)
            ),
        });
    }

    let raw = read_http_body_capped(resp, MAX_SCRAPE_RESPONSE_BYTES).await?;
    parse_http_scrape_response(&raw, &info_hash, &final_host, &final_url)
}

/// BEP-15 UDP tracker scrape (connect action=0 -> scrape action=2).
/// Fail-closed blocked when `cfg.proxy_url` is set; enforces SSRF and `bind_interface`.
pub async fn scrape_udp(
    announce_url: &str,
    info_hash: [u8; 20],
    is_private: bool,
    cfg: &BtNativeConfig,
    timeout: Duration,
) -> Result<ScrapeStats> {
    crate::policy::check_tracker_url_policy(announce_url, cfg)?;
    check_scrape_quarantine(announce_url, is_private)?;
    let effective_timeout = timeout
        .min(SCRAPE_TIMEOUT_MAX)
        .max(Duration::from_millis(50));
    let (sock, target_addr, tracker_host) = connect_udp_tracker_socket(
        announce_url,
        cfg.ssrf_mitigation,
        cfg.bind_interface.as_deref(),
        cfg.proxy_url.as_deref(),
        "scrape",
    )
    .await?;

    let (tx_id2, scrape_resp) = udp_execute_with_conn_cache(
        &sock,
        target_addr,
        effective_timeout,
        "scrape",
        |conn_id, tx_id2| {
            let mut req = vec![0u8; 36];
            req[0..8].copy_from_slice(&conn_id.to_be_bytes());
            req[8..12].copy_from_slice(&2u32.to_be_bytes()); // action = scrape
            req[12..16].copy_from_slice(&tx_id2.to_be_bytes());
            req[16..36].copy_from_slice(&info_hash);
            req
        },
    )
    .await
    .map_err(|e| match e {
        MonarrError::Transfer { backend, message } => MonarrError::Transfer {
            backend,
            message: redact_error_urls(&message),
        },
        other => other,
    })?;

    if scrape_resp.len() < 20 {
        return Err(MonarrError::Transfer {
            backend: "native_bt".into(),
            message: "udp scrape response too short".into(),
        });
    }
    let action = u32::from_be_bytes(scrape_resp[0..4].try_into().unwrap_or([0; 4]));
    let resp_tx = u32::from_be_bytes(scrape_resp[4..8].try_into().unwrap_or([0; 4]));
    if action != 2 || resp_tx != tx_id2 {
        return Err(MonarrError::Transfer {
            backend: "native_bt".into(),
            message: "udp scrape action/tx mismatch".into(),
        });
    }
    let complete = u32::from_be_bytes(scrape_resp[8..12].try_into().unwrap_or([0; 4]));
    let downloaded = u32::from_be_bytes(scrape_resp[12..16].try_into().unwrap_or([0; 4]));
    let incomplete = u32::from_be_bytes(scrape_resp[16..20].try_into().unwrap_or([0; 4]));

    Ok(ScrapeStats {
        tracker_host,
        complete,
        downloaded,
        incomplete,
        scraped_at: Utc::now(),
    })
}

/// Scrape tracker seeder/completed/leecher counts across a torrent's announce URLs with full
/// policy, SSRF, proxy kill-switch, and secret-redaction guards.
pub async fn scrape_torrent_with_guard(
    http: &Client,
    announce_urls: &[String],
    info_hash: [u8; 20],
    is_private: bool,
    cfg: &BtNativeConfig,
    timeout: Duration,
) -> Result<ScrapeStats> {
    if announce_urls.is_empty() {
        return Err(MonarrError::Transfer {
            backend: "native_bt".into(),
            message: "torrent has no tracker announce URLs to scrape".into(),
        });
    }
    for raw_url in announce_urls {
        crate::policy::check_tracker_url_policy(raw_url, cfg)?;
        check_scrape_quarantine(raw_url, is_private)?;
    }
    let effective_timeout = timeout
        .min(SCRAPE_TIMEOUT_MAX)
        .max(Duration::from_millis(50));
    let mut last_err: Option<MonarrError> = None;

    for raw_url in announce_urls {
        let trimmed = raw_url.trim();
        if trimmed.is_empty() {
            continue;
        }
        let lower = trimmed.to_ascii_lowercase();
        let res = if lower.starts_with("udp://") {
            scrape_udp(trimmed, info_hash, is_private, cfg, effective_timeout).await
        } else if lower.starts_with("http://") || lower.starts_with("https://") {
            match derive_http_scrape_url(trimmed) {
                Some(scrape_url) => {
                    scrape_http(
                        http,
                        &scrape_url,
                        info_hash,
                        is_private,
                        cfg,
                        effective_timeout,
                    )
                    .await
                }
                None => Err(MonarrError::Transfer {
                    backend: "native_bt".into(),
                    message: format!(
                        "tracker URL does not conform to BEP-48 scrape convention ({})",
                        redact_url_secrets(trimmed)
                    ),
                }),
            }
        } else {
            Err(MonarrError::Transfer {
                backend: "native_bt".into(),
                message: format!(
                    "unsupported tracker scheme: {}",
                    redact_url_secrets(trimmed)
                ),
            })
        };
        match res {
            Ok(stats) => return Ok(stats),
            Err(e) => last_err = Some(e),
        }
    }

    Err(last_err.unwrap_or_else(|| MonarrError::Transfer {
        backend: "native_bt".into(),
        message: "no scrapeable tracker URL succeeded".into(),
    }))
}

/// Redact secrets inside any embedded `http://`, `https://`, or `udp://` URLs
/// while preserving surrounding error diagnostics (HTTP status, timeout reason, etc.).
pub fn redact_error_urls(msg: &str) -> String {
    let mut out = String::with_capacity(msg.len());
    let mut rest = msg;
    while !rest.is_empty() {
        let lower = rest.to_ascii_lowercase();
        let next_pos = ["http://", "https://", "udp://"]
            .iter()
            .filter_map(|scheme| lower.find(scheme))
            .min();
        let Some(start) = next_pos else {
            out.push_str(rest);
            break;
        };
        out.push_str(&rest[..start]);
        let tail = &rest[start..];
        let end = tail
            .find(|c: char| c.is_whitespace() || matches!(c, ')' | ']' | '"' | '\'' | '<' | '>'))
            .unwrap_or(tail.len());
        out.push_str(&redact_url_secrets(&tail[..end]));
        rest = &tail[end..];
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redact_error_urls_preserves_prose_and_scrubs_passkeys() {
        let msg = "tracker announce failed (https://landof.tv/0123456789abcdef0123456789abcdef/announce?passkey=secret99&key=k1): connection timed out";
        let clean = redact_error_urls(msg);
        assert!(clean.starts_with("tracker announce failed (https://landof.tv/"));
        assert!(clean.ends_with(": connection timed out"));
        assert!(!clean.contains("0123456789abcdef"));
        assert!(!clean.contains("secret99"));
        assert!(!clean.contains("k1"));
        assert!(clean.contains("REDACTED"));
    }

    #[test]
    fn failed_periodic_announce_respects_min_interval_before_retry() {
        let mut session = TrackerSession::new(false);
        session.session_started = true;
        session.min_interval_secs = 90;
        let now = Instant::now();
        let planned = session
            .plan_announce(AnnounceEvent::None, 4096, false, now, true)
            .unwrap();
        session.commit_announce_failure(
            "https://tracker.example/announce",
            &planned,
            "http 503",
            5,
            now,
        );
        assert_eq!(session.next_due_event(now + Duration::from_secs(40)), None);
        let due_at = now + Duration::from_secs(91);
        assert_eq!(session.next_due_event(due_at), Some(AnnounceEvent::None));
        assert!(session
            .plan_announce(AnnounceEvent::None, 4096, false, due_at, false)
            .is_some());
    }

    #[test]
    fn plan_announce_skips_stopped_when_session_not_started() {
        let mut session = TrackerSession::new(false);
        let now = Instant::now();
        assert!(session
            .plan_announce(AnnounceEvent::Stopped, 1024, false, now, true)
            .is_none());

        session.session_started = true;
        let stopped = session.plan_announce(AnnounceEvent::Stopped, 1024, false, now, true);
        assert!(stopped.is_some());
        assert_eq!(stopped.unwrap().event, AnnounceEvent::Stopped);
    }

    #[test]
    fn parse_http_announce_response_decodes_compact_ipv6_peers6_and_mixed_peers() {
        use std::collections::BTreeMap;

        let v4_peer: SocketAddr = "203.0.113.42:51413".parse().unwrap();
        let v6_peer_a: SocketAddr = "[2001:db8::10]:6881".parse().unwrap();
        let v6_peer_b: SocketAddr = "[2001:db8:cafe::2]:51414".parse().unwrap();

        let mut peers4 = Vec::new();
        if let SocketAddr::V4(v4) = v4_peer {
            peers4.extend_from_slice(&v4.ip().octets());
            peers4.extend_from_slice(&v4.port().to_be_bytes());
        }

        let mut peers6 = Vec::new();
        for addr in [v6_peer_a, v6_peer_b] {
            if let SocketAddr::V6(v6) = addr {
                peers6.extend_from_slice(&v6.ip().octets());
                peers6.extend_from_slice(&v6.port().to_be_bytes());
            }
        }
        // Append an unspecified IPv6 and a zero-port IPv6 that must be filtered out,
        // plus 5 truncated trailing bytes that must not panic.
        peers6.extend_from_slice(&Ipv6Addr::UNSPECIFIED.octets());
        peers6.extend_from_slice(&6881u16.to_be_bytes());
        peers6.extend_from_slice(&"2001:db8::99".parse::<Ipv6Addr>().unwrap().octets());
        peers6.extend_from_slice(&0u16.to_be_bytes());
        peers6.extend_from_slice(&[0xaa, 0xbb, 0xcc, 0xdd, 0xee]);

        let mut dict = BTreeMap::new();
        dict.insert(b"interval".to_vec(), BencodeValue::Int(900));
        dict.insert(b"min interval".to_vec(), BencodeValue::Int(60));
        dict.insert(b"complete".to_vec(), BencodeValue::Int(12));
        dict.insert(b"incomplete".to_vec(), BencodeValue::Int(4));
        dict.insert(b"peers".to_vec(), BencodeValue::Bytes(peers4));
        dict.insert(b"peers6".to_vec(), BencodeValue::Bytes(peers6));

        let raw = BencodeValue::Dict(dict).encode();
        let resp = parse_http_announce_response(&raw).unwrap();
        assert_eq!(resp.interval, 900);
        assert_eq!(resp.min_interval, Some(60));
        assert_eq!(resp.complete, Some(12));
        assert_eq!(resp.incomplete, Some(4));
        assert_eq!(resp.peers, vec![v4_peer, v6_peer_a, v6_peer_b]);
    }

    #[test]
    fn parse_compact_peers6_handles_short_and_truncated_buffers_without_panic() {
        assert!(parse_compact_peers_v6(&[]).is_empty());
        assert!(parse_compact_peers_v6(&[1, 2, 3, 4, 5]).is_empty());
        assert!(parse_compact_peers_v6(&[0x20; 17]).is_empty());

        let mut one_plus_tail = Vec::new();
        let expected: SocketAddr = "[2606:4700:4700::1111]:443".parse().unwrap();
        if let SocketAddr::V6(v6) = expected {
            one_plus_tail.extend_from_slice(&v6.ip().octets());
            one_plus_tail.extend_from_slice(&v6.port().to_be_bytes());
        }
        one_plus_tail.extend_from_slice(&[0xff; 17]);
        assert_eq!(parse_compact_peers_v6(&one_plus_tail), vec![expected]);
    }

    #[test]
    fn udp_bind_addr_matches_target_ip_family() {
        let v4: SocketAddr = "198.51.100.1:6969".parse().unwrap();
        let v6: SocketAddr = "[2001:db8::1]:6969".parse().unwrap();
        assert_eq!(udp_bind_addr_for_target(v4), "0.0.0.0:0");
        assert_eq!(udp_bind_addr_for_target(v6), "[::]:0");
    }

    #[tokio::test]
    async fn read_http_body_capped_enforces_streaming_size_limit() {
        use axum::{routing::get, Router};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let app = Router::new()
            .route("/small", get(|| async { vec![b'a'; 128] }))
            .route("/big", get(|| async { vec![b'x'; 1024] }));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let chunked_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let chunked_addr = chunked_listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = chunked_listener.accept().await {
                let mut req_buf = [0u8; 1024];
                let _ = sock.read(&mut req_buf).await;
                let _ = sock
                    .write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n")
                    .await;
                let chunk = vec![b'z'; 512];
                let _ = sock.write_all(b"200\r\n").await;
                let _ = sock.write_all(&chunk).await;
                let _ = sock.write_all(b"\r\n0\r\n\r\n").await;
            }
        });

        let client = Client::builder().no_proxy().build().unwrap();
        let ok_resp = client
            .get(format!("http://{addr}/small"))
            .send()
            .await
            .unwrap();
        let ok_bytes = read_http_body_capped(ok_resp, 256).await.unwrap();
        assert_eq!(ok_bytes.len(), 128);

        let big_resp = client
            .get(format!("http://{addr}/big"))
            .send()
            .await
            .unwrap();
        let err = read_http_body_capped(big_resp, 256).await.unwrap_err();
        assert!(err.to_string().contains("exceeds 256 bytes limit"));

        let streamed_resp = client
            .get(format!("http://{chunked_addr}/streamed"))
            .send()
            .await
            .unwrap();
        let err_streamed = read_http_body_capped(streamed_resp, 256).await.unwrap_err();
        assert!(err_streamed.to_string().contains("exceeds 256 bytes limit"));
    }

    #[test]
    fn stopped_announce_failure_preserves_stats_and_retains_retry_state() {
        let mut session = TrackerSession::new(false);
        session.session_started = true;
        session.record_uploaded(4096);
        session.record_downloaded(8192);
        let now = Instant::now();

        let stopped = session
            .plan_announce(AnnounceEvent::Stopped, 0, true, now, true)
            .unwrap();
        assert_eq!(stopped.uploaded, 4096);
        assert_eq!(stopped.downloaded, 8192);

        session.commit_announce_failure(
            "https://tracker.example/announce",
            &stopped,
            "connection reset",
            12,
            now,
        );

        assert!(session.pending_stopped);
        assert_eq!(session.session_uploaded, 4096);
        assert_eq!(session.session_downloaded, 8192);

        let retry_at = now + Duration::from_secs(31);
        assert_eq!(
            session.next_due_event(retry_at),
            Some(AnnounceEvent::Stopped)
        );
        let retry_plan = session
            .plan_announce(AnnounceEvent::Stopped, 0, true, retry_at, true)
            .unwrap();
        assert_eq!(retry_plan.uploaded, 4096);
        assert_eq!(retry_plan.downloaded, 8192);

        let ok_resp = AnnounceResponse {
            interval: 1800,
            min_interval: None,
            complete: Some(1),
            incomplete: Some(0),
            peers: Vec::new(),
            warning_message: None,
            tracker_id: None,
        };
        session.commit_announce_success(
            "https://tracker.example/announce",
            &retry_plan,
            &ok_resp,
            8,
            retry_at,
        );
        assert!(!session.pending_stopped);
        assert_eq!(session.session_uploaded, 0);
        assert_eq!(session.session_downloaded, 0);
        assert_eq!(
            session.next_due_event(retry_at + Duration::from_secs(5)),
            None
        );
    }

    #[tokio::test]
    async fn announce_udp_parses_bep15_action3_error_and_retransmits_on_drop() {
        // 1) Action 3 error packet surfaced cleanly on announce.
        let err_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let err_addr = err_sock.local_addr().unwrap();
        tokio::spawn(async move {
            let mut buf = [0u8; 256];
            if let Ok((n, peer)) = err_sock.recv_from(&mut buf).await {
                if n >= 16 {
                    let tx = &buf[12..16];
                    let mut conn = [0u8; 16];
                    conn[0..4].copy_from_slice(&0u32.to_be_bytes());
                    conn[4..8].copy_from_slice(tx);
                    conn[8..16].copy_from_slice(&0x1122334455667788u64.to_be_bytes());
                    let _ = err_sock.send_to(&conn, peer).await;
                }
            }
            if let Ok((n, peer)) = err_sock.recv_from(&mut buf).await {
                if n >= 16 {
                    let tx = &buf[12..16];
                    let msg = b"torrent not registered";
                    let mut pkt = Vec::with_capacity(8 + msg.len());
                    pkt.extend_from_slice(&3u32.to_be_bytes());
                    pkt.extend_from_slice(tx);
                    pkt.extend_from_slice(msg);
                    let _ = err_sock.send_to(&pkt, peer).await;
                }
            }
        });

        let params_err = AnnounceParams {
            announce_url: format!("udp://{err_addr}/announce"),
            info_hash: [1u8; 20],
            peer_id: [2u8; 20],
            port: 51413,
            uploaded: 0,
            downloaded: 0,
            left: 100,
            event: AnnounceEvent::Started,
            numwant: 50,
            key: Some("AABBCCDD".into()),
            ..Default::default()
        };
        let err = announce_udp(&params_err, Duration::from_secs(2), false, None, None)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("torrent not registered"),
            "unexpected udp error: {err}"
        );

        // 2) Drops first connect packet, succeeds on bounded retransmit.
        let retry_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let retry_addr = retry_sock.local_addr().unwrap();
        tokio::spawn(async move {
            let mut buf = [0u8; 256];
            // Drop first connect packet
            let _ = retry_sock.recv_from(&mut buf).await;
            // Reply to retransmitted connect packet
            if let Ok((n, peer)) = retry_sock.recv_from(&mut buf).await {
                if n >= 16 {
                    let tx = &buf[12..16];
                    let mut conn = [0u8; 16];
                    conn[0..4].copy_from_slice(&0u32.to_be_bytes());
                    conn[4..8].copy_from_slice(tx);
                    conn[8..16].copy_from_slice(&0x99u64.to_be_bytes());
                    let _ = retry_sock.send_to(&conn, peer).await;
                }
            }
            // Reply to announce packet
            if let Ok((n, peer)) = retry_sock.recv_from(&mut buf).await {
                if n >= 16 {
                    let tx = &buf[12..16];
                    let mut ann = vec![0u8; 26];
                    ann[0..4].copy_from_slice(&1u32.to_be_bytes());
                    ann[4..8].copy_from_slice(tx);
                    ann[8..12].copy_from_slice(&900u32.to_be_bytes());
                    ann[12..16].copy_from_slice(&2u32.to_be_bytes());
                    ann[16..20].copy_from_slice(&5u32.to_be_bytes());
                    ann[20..24].copy_from_slice(&[203, 0, 113, 9]);
                    ann[24..26].copy_from_slice(&6881u16.to_be_bytes());
                    let _ = retry_sock.send_to(&ann, peer).await;
                }
            }
        });

        let params_ok = AnnounceParams {
            announce_url: format!("udp://{retry_addr}/announce"),
            info_hash: [3u8; 20],
            peer_id: [4u8; 20],
            port: 51413,
            uploaded: 0,
            downloaded: 0,
            left: 100,
            event: AnnounceEvent::Started,
            numwant: 50,
            key: Some("11223344".into()),
            ..Default::default()
        };
        let ok = announce_udp(&params_ok, Duration::from_millis(900), false, None, None)
            .await
            .unwrap();
        assert_eq!(ok.interval, 900);
        assert_eq!(ok.complete, Some(5));
        assert_eq!(ok.incomplete, Some(2));
        assert_eq!(ok.peers, vec!["203.0.113.9:6881".parse().unwrap()]);
    }

    #[tokio::test]
    async fn bep3_tracker_id_corrupt_supportcrypto_and_bep7_hint_in_http_announce() {
        use axum::{extract::Query, routing::get, Router};
        use std::sync::{Arc, Mutex};
        use tokio::net::TcpListener;

        let seen_queries: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let sq = Arc::clone(&seen_queries);
        let call_no = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let cn = Arc::clone(&call_no);
        let app = Router::new().route(
            "/announce",
            get(
                move |raw_q: axum::extract::RawQuery,
                      _q: Query<std::collections::HashMap<String, String>>| {
                    let sq = Arc::clone(&sq);
                    let cn = Arc::clone(&cn);
                    async move {
                        sq.lock().unwrap().push(raw_q.0.unwrap_or_default());
                        let idx = cn.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        let mut d = std::collections::BTreeMap::new();
                        d.insert(b"interval".to_vec(), BencodeValue::Int(900));
                        d.insert(b"peers".to_vec(), BencodeValue::Bytes(vec![]));
                        if idx == 0 {
                            d.insert(
                                b"tracker id".to_vec(),
                                BencodeValue::Bytes(b"trk/id+1".to_vec()),
                            );
                        }
                        BencodeValue::Dict(d).encode()
                    }
                },
            ),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let http = Client::builder().no_proxy().build().unwrap();
        let mut session = TrackerSession::new(false);
        session.record_corrupt(32_768);
        let now = Instant::now();
        let p1 = session
            .plan_announce(AnnounceEvent::Started, 1024, false, now, true)
            .unwrap();
        assert_eq!(p1.corrupt, 32_768);
        assert!(p1.tracker_id.is_none());

        let r1 = announce_with_guard(
            &http,
            &AnnounceParams {
                announce_url: format!("http://{addr}/announce"),
                info_hash: [0x11; 20],
                peer_id: *b"-MN0100-123456789012",
                port: 6881,
                uploaded: p1.uploaded,
                downloaded: p1.downloaded,
                left: p1.left,
                event: p1.event,
                numwant: p1.numwant,
                key: Some(p1.key.clone()),
                is_private: false,
                corrupt: p1.corrupt,
                tracker_id: p1.tracker_id.clone(),
                encryption_mode: EncryptionMode::Require,
                announce_dual_stack_ip: true,
                listen_addr: "[::]:6881".into(),
                announce_ipv4: None,
                announce_ipv6: Some("2606:4700:4700::1111".parse().unwrap()),
                approved_private_trackers: Vec::new(),
            },
            Duration::from_secs(3),
            false,
            None,
            None,
            "Monarr/0.1.0",
        )
        .await
        .unwrap();
        session.commit_announce_success(&format!("http://{addr}/announce"), &p1, &r1, 5, now);
        assert_eq!(session.tracker_id.as_deref(), Some(b"trk/id+1".as_slice()));

        // Second response omits `tracker id` -> session retains and echoes &trackerid=trk%2Fid%2B1.
        let p2 = session
            .plan_announce(
                AnnounceEvent::None,
                0,
                true,
                now + Duration::from_secs(10),
                true,
            )
            .unwrap();
        let r2 = announce_with_guard(
            &http,
            &AnnounceParams {
                announce_url: format!("http://{addr}/announce"),
                info_hash: [0x11; 20],
                peer_id: *b"-MN0100-123456789012",
                port: 6881,
                uploaded: p2.uploaded,
                downloaded: p2.downloaded,
                left: p2.left,
                event: p2.event,
                numwant: p2.numwant,
                key: Some(p2.key.clone()),
                is_private: false,
                corrupt: p2.corrupt,
                tracker_id: p2.tracker_id.clone(),
                encryption_mode: EncryptionMode::Disabled,
                announce_dual_stack_ip: false,
                listen_addr: "0.0.0.0:6881".into(),
                announce_ipv4: None,
                announce_ipv6: None,
                approved_private_trackers: Vec::new(),
            },
            Duration::from_secs(3),
            false,
            None,
            None,
            "Monarr/0.1.0",
        )
        .await
        .unwrap();
        session.commit_announce_success(
            &format!("http://{addr}/announce"),
            &p2,
            &r2,
            5,
            now + Duration::from_secs(10),
        );
        assert_eq!(session.tracker_id.as_deref(), Some(b"trk/id+1".as_slice()));

        let qs = seen_queries.lock().unwrap();
        assert!(qs[0].contains("corrupt=32768"));
        assert!(qs[0].contains("supportcrypto=1"));
        assert!(qs[0].contains("requirecrypto=1"));
        assert!(qs[0].contains("ipv6=2606%3A4700%3A4700%3A%3A1111"));
        assert!(!qs[0].contains("trackerid="));

        assert!(qs[1].contains("trackerid=trk%2Fid%2B1"));
        assert!(!qs[1].contains("supportcrypto="));
        assert!(!qs[1].contains("ipv6="));
    }

    #[test]
    fn bep31_retry_in_minutes_and_never_stops_automatic_retries() {
        let mut dict_mins = std::collections::BTreeMap::new();
        dict_mins.insert(
            b"failure reason".to_vec(),
            BencodeValue::Bytes(b"tracker overloaded".to_vec()),
        );
        dict_mins.insert(b"retry in".to_vec(), BencodeValue::Int(5));
        let out_mins =
            parse_http_announce_outcome(&BencodeValue::Dict(dict_mins).encode(), Some(200))
                .unwrap();
        let AnnounceOutcome::Failure(f_mins) = out_mins else {
            panic!("expected failure");
        };
        assert_eq!(f_mins.retry, TrackerRetryDirective::AfterSecs(300));

        let mut dict_never = std::collections::BTreeMap::new();
        dict_never.insert(
            b"failure reason".to_vec(),
            BencodeValue::Bytes(b"not a tracker".to_vec()),
        );
        dict_never.insert(b"retry in".to_vec(), BencodeValue::Bytes(b"never".to_vec()));
        let out_never =
            parse_http_announce_outcome(&BencodeValue::Dict(dict_never).encode(), Some(200))
                .unwrap();
        let AnnounceOutcome::Failure(f_never) = out_never else {
            panic!("expected failure");
        };
        assert_eq!(f_never.retry, TrackerRetryDirective::Never);

        assert_eq!(
            classify_fatal_failure_reason("Unregistered torrent", Some(200)),
            TrackerRetryDirective::Never
        );

        let mut session = TrackerSession::new(false);
        let now = Instant::now();
        let p = session
            .plan_announce(AnnounceEvent::Started, 1024, false, now, true)
            .unwrap();
        let url = "https://priv.tracker/announce".to_string();
        session.commit_announce_failure_with_directive(
            &url,
            &p,
            "tracker overloaded",
            TrackerRetryDirective::AfterSecs(300),
            std::slice::from_ref(&url),
            10,
            now,
        );
        assert_eq!(session.next_due_event(now + Duration::from_secs(60)), None);
        assert_eq!(
            session.next_due_event(now + Duration::from_secs(301)),
            Some(AnnounceEvent::Started)
        );

        session.commit_announce_failure_with_directive(
            &url,
            &p,
            "Unregistered torrent",
            TrackerRetryDirective::Never,
            std::slice::from_ref(&url),
            10,
            now + Duration::from_secs(301),
        );
        assert!(session.dead_urls.contains(&url));
        assert_eq!(
            session.next_due_event(now + Duration::from_secs(999_999)),
            None
        );
    }

    #[test]
    fn tracker_identity_ignores_scheme_and_port_for_named_hosts_only() {
        let id = tracker_identity;
        assert_eq!(
            id("http://Tracker.Example:2710/abc123/announce"),
            id("https://tracker.example/abc123/announce")
        );
        // Different passkey path, query, or host: different tracker.
        assert_ne!(
            id("https://tracker.example/abc123/announce"),
            id("https://tracker.example/zzz999/announce")
        );
        assert_ne!(
            id("https://tracker.example/announce?passkey=a"),
            id("https://tracker.example/announce?passkey=b")
        );
        assert_ne!(
            id("https://tracker.example/announce"),
            id("https://backup.example/announce")
        );
        // Subdomains are not assumed to be the same service.
        assert_ne!(
            id("https://t1.example.org/announce"),
            id("https://t2.example.org/announce")
        );
        // IP literals: the port is part of the identity.
        assert_ne!(
            id("http://127.0.0.1:7001/announce"),
            id("http://127.0.0.1:7002/announce")
        );
        assert_eq!(
            id("http://127.0.0.1:80/announce"),
            id("http://127.0.0.1/announce")
        );
    }

    #[test]
    fn completed_follows_a_tracker_switch_only_to_trackers_that_saw_the_download() {
        let a = "https://a.example/announce";
        let b = "https://b.example/announce";
        let ok = AnnounceResponse {
            interval: 1800,
            min_interval: Some(60),
            complete: None,
            incomplete: None,
            peers: Vec::new(),
            warning_message: None,
            tracker_id: None,
        };
        let now = Instant::now();

        // Leeched on A only, finishes while switching to B: B must not be told `completed`.
        let mut s = TrackerSession::new(false);
        let p = s
            .plan_announce(AnnounceEvent::Started, 1000, false, now, true)
            .unwrap();
        s.commit_announce_success(a, &p, &ok, 1, now);
        assert!(s.leeched_identities.contains(&tracker_identity(a)));
        s.reset_for_tracker_switch(b, true);
        assert!(!s.pending_completed);
        assert!(s.pending_started && !s.session_started);
        assert_eq!(s.session_uploaded, 0);

        // Leeched on A and on B, then completion is owed while returning to A.
        let mut s = TrackerSession::new(false);
        let p_a = s
            .plan_announce(AnnounceEvent::Started, 1000, false, now, true)
            .unwrap();
        s.commit_announce_success(a, &p_a, &ok, 1, now);
        s.reset_for_tracker_switch(b, false);
        let p_b = s
            .plan_announce(AnnounceEvent::Started, 1000, false, now, true)
            .unwrap();
        s.commit_announce_success(b, &p_b, &ok, 1, now);
        s.reset_for_tracker_switch(a, true);
        assert!(s.pending_completed);
        // `started` first, then `completed` after the tracker's minimum interval, once.
        let p = s
            .plan_announce(AnnounceEvent::Started, 0, true, now, true)
            .unwrap();
        s.commit_announce_success(a, &p, &ok, 1, now);
        assert_eq!(s.next_due_event(now + Duration::from_secs(59)), None);
        assert_eq!(
            s.next_due_event(now + Duration::from_secs(60)),
            Some(AnnounceEvent::Completed)
        );
        let p = s
            .plan_announce(
                AnnounceEvent::Completed,
                0,
                true,
                now + Duration::from_secs(60),
                true,
            )
            .unwrap();
        s.commit_announce_success(a, &p, &ok, 1, now + Duration::from_secs(60));
        assert!(s.completed_sent && !s.pending_completed);
        assert_eq!(s.completed_fire_count, 1);

        // A torrent that was already complete when added never owes `completed`.
        let mut seeded = TrackerSession::new(true);
        seeded.reset_for_tracker_switch(a, true);
        assert!(!seeded.pending_completed);
    }

    #[test]
    fn unregistered_after_ack_goes_dormant_and_only_dies_with_healthy_host_evidence() {
        let unreg = TrackerFailure {
            reason: "Unregistered torrent".into(),
            retry: TrackerRetryDirective::Never,
            http_status: Some(200),
            tracker_directed: false,
        };
        let url = "https://priv.tracker/announce".to_string();
        let t0 = Instant::now();
        let inconclusive = TrackerHostHealth::default();
        let outage = TrackerHostHealth {
            healthy: 2,
            registration_failing: 3,
        };
        let healthy = TrackerHostHealth {
            healthy: 4,
            registration_failing: 1,
        };
        assert!(outage.outage_suspected() && !outage.confirmed_healthy());
        assert!(healthy.confirmed_healthy() && !healthy.outage_suspected());
        assert!(!inconclusive.confirmed_healthy());

        // Acknowledged seeding session with unreported upload.
        let mut s = TrackerSession::new(true);
        let ok = AnnounceResponse {
            interval: 2700,
            min_interval: Some(900),
            complete: Some(1),
            incomplete: Some(0),
            peers: Vec::new(),
            warning_message: None,
            tracker_id: None,
        };
        let p0 = s
            .plan_announce(AnnounceEvent::Started, 0, true, t0, true)
            .unwrap();
        s.commit_announce_success(&url, &p0, &ok, 5, t0);
        s.record_uploaded(1_000_000);

        // Each dormant failure keeps the session, the counters and a slow retry.
        let mut now = t0;
        for round in 1..=4u32 {
            now += Duration::from_secs(3600);
            let p = s
                .plan_announce(AnnounceEvent::None, 0, true, now, false)
                .unwrap();
            // Even a healthy-looking host cannot kill it before 3 failures over 2 h.
            let d = s.effective_retry_directive(&unreg, now, outage);
            assert_eq!(d, TrackerRetryDirective::Dormant);
            s.commit_announce_failure_with_directive(
                &url,
                &p,
                "Unregistered torrent",
                d,
                std::slice::from_ref(&url),
                5,
                now,
            );
            assert_eq!(s.dormant_failures, round);
            assert!(s.dead_urls.is_empty());
            assert!(s.session_started && s.registration_failing);
            assert_eq!(s.session_uploaded, 1_000_000);
            // Never sooner than the tracker interval (2700 s), at most +10% jitter.
            assert_eq!(s.next_due_event(now + Duration::from_secs(2699)), None);
            assert_eq!(
                s.next_due_event(now + Duration::from_secs(2700 + 270)),
                Some(AnnounceEvent::None)
            );
        }

        // An outage or an inconclusive picture never promotes, however long it lasts.
        let late = now + Duration::from_secs(48 * 3600);
        assert_eq!(
            s.effective_retry_directive(&unreg, late, outage),
            TrackerRetryDirective::Dormant
        );
        assert_eq!(
            s.effective_retry_directive(&unreg, late, inconclusive),
            TrackerRetryDirective::Dormant
        );
        // Siblings announce fine + >=3 failures over >=2 h: this torrent really is gone.
        assert_eq!(
            s.effective_retry_directive(&unreg, late, healthy),
            TrackerRetryDirective::Never
        );

        // Recovery: the next success reports the accumulated upload and clears dormancy.
        let p = s
            .plan_announce(AnnounceEvent::None, 0, true, late, false)
            .unwrap();
        assert_eq!(p.uploaded, 1_000_000);
        s.commit_announce_success(&url, &p, &ok, 5, late);
        assert_eq!(s.dormant_failures, 0);
        assert!(s.dormant_since.is_none() && !s.registration_failing);

        // A healthy host alone is not enough on the first failures.
        let mut quick = TrackerSession::new(true);
        quick.ever_announced_ok = true;
        assert_eq!(
            quick.effective_retry_directive(&unreg, t0, healthy),
            TrackerRetryDirective::Dormant
        );
    }

    #[test]
    fn unregistered_on_fresh_session_retries_within_grace_then_goes_permanent() {
        let unreg = |directed: bool| TrackerFailure {
            reason: "Unregistered torrent".into(),
            retry: TrackerRetryDirective::Never,
            http_status: Some(200),
            tracker_directed: directed,
        };
        let url = "https://priv.tracker/announce".to_string();
        let now = Instant::now();

        // Never acknowledged: short retries, torrent stays alive and still owes `started`.
        let mut fresh = TrackerSession::new(false);
        let p = fresh
            .plan_announce(AnnounceEvent::Started, 1024, false, now, true)
            .unwrap();
        let d0 = fresh.effective_retry_directive(&unreg(false), now, TrackerHostHealth::default());
        assert_eq!(d0, TrackerRetryDirective::AfterSecs(5));
        fresh.commit_announce_failure_with_directive(
            &url,
            &p,
            "Unregistered torrent",
            d0,
            std::slice::from_ref(&url),
            1,
            now,
        );
        assert!(fresh.dead_urls.is_empty());
        assert_eq!(
            fresh.next_due_event(now + Duration::from_secs(6)),
            Some(AnnounceEvent::Started)
        );
        assert_eq!(
            fresh.effective_retry_directive(
                &unreg(false),
                now + Duration::from_secs(6),
                TrackerHostHealth::default()
            ),
            TrackerRetryDirective::AfterSecs(10)
        );
        // Grace window exhausted -> permanent.
        assert_eq!(
            fresh.effective_retry_directive(
                &unreg(false),
                now + Duration::from_secs(REGISTRATION_GRACE_SECS),
                TrackerHostHealth::default()
            ),
            TrackerRetryDirective::Never
        );
        // Explicit BEP-31 `retry in: never` is honored even inside the window.
        assert_eq!(
            fresh.effective_retry_directive(&unreg(true), now, TrackerHostHealth::default()),
            TrackerRetryDirective::Never
        );
        // Non-registration fatal reasons get no grace.
        let banned = TrackerFailure {
            reason: "Invalid passkey".into(),
            retry: TrackerRetryDirective::Never,
            http_status: Some(200),
            tracker_directed: false,
        };
        assert_eq!(
            fresh.effective_retry_directive(&banned, now, TrackerHostHealth::default()),
            TrackerRetryDirective::Never
        );

        // Bare CDN/WAF statuses keep backing off; only 410 Gone is permanent.
        for status in [401, 403, 404, 502] {
            assert_eq!(
                classify_fatal_failure_reason("", Some(status)),
                TrackerRetryDirective::Backoff
            );
        }
        assert_eq!(
            classify_fatal_failure_reason("", Some(410)),
            TrackerRetryDirective::Never
        );
    }

    #[test]
    fn torrent_not_found_follows_registration_grace_and_dormant() {
        let not_found = TrackerFailure {
            reason: "Torrent not found".into(),
            retry: classify_fatal_failure_reason("Torrent not found", Some(200)),
            http_status: Some(200),
            tracker_directed: false,
        };
        assert_eq!(not_found.retry, TrackerRetryDirective::Never);

        let url = "https://priv.tracker/announce".to_string();
        let t0 = Instant::now();

        // Fresh never-acknowledged session: "torrent not found" enters registration grace.
        let mut fresh = TrackerSession::new(false);
        let p = fresh
            .plan_announce(AnnounceEvent::Started, 1024, false, t0, true)
            .unwrap();
        let d0 = fresh.effective_retry_directive(&not_found, t0, TrackerHostHealth::default());
        assert_eq!(d0, TrackerRetryDirective::AfterSecs(5));
        fresh.commit_announce_failure_with_directive(
            &url,
            &p,
            "Torrent not found",
            d0,
            std::slice::from_ref(&url),
            1,
            t0,
        );
        assert!(fresh.dead_urls.is_empty());
        assert!(fresh.registration_failing);
        // After grace expires, fresh session gives up permanently.
        assert_eq!(
            fresh.effective_retry_directive(
                &not_found,
                t0 + Duration::from_secs(REGISTRATION_GRACE_SECS),
                TrackerHostHealth::default(),
            ),
            TrackerRetryDirective::Never
        );

        // Previously acknowledged session: "torrent not found" goes dormant instead of dying.
        let mut acked = TrackerSession::new(true);
        let ok = AnnounceResponse {
            interval: 1800,
            min_interval: Some(60),
            complete: Some(1),
            incomplete: Some(0),
            peers: Vec::new(),
            warning_message: None,
            tracker_id: None,
        };
        let p0 = acked
            .plan_announce(AnnounceEvent::Started, 0, true, t0, true)
            .unwrap();
        acked.commit_announce_success(&url, &p0, &ok, 5, t0);
        assert_eq!(acked.last_ok_instant, Some(t0));
        let outage = TrackerHostHealth {
            healthy: 0,
            registration_failing: 3,
        };
        assert_eq!(
            acked.effective_retry_directive(&not_found, t0 + Duration::from_secs(60), outage),
            TrackerRetryDirective::Dormant
        );
    }

    #[test]
    fn push_parked_stop_deduplicates_by_identity_and_bounds_at_eight() {
        let mut s = TrackerSession::new(false);
        let make = |url: &str, uploaded: u64| ParkedStop {
            announce_url: url.to_string(),
            uploaded,
            downloaded: 0,
            corrupt: 0,
            left: 0,
            key: "AAAABBBB".to_string(),
            tracker_id: None,
            attempts: 0,
        };

        // Scheme/port aliases share tracker_identity and replace the older entry.
        s.push_parked_stop(make("http://tracker.example:2710/announce", 100));
        s.push_parked_stop(make("https://tracker.example/announce", 250));
        assert_eq!(s.parked_stops.len(), 1);
        assert_eq!(s.parked_stops[0].uploaded, 250);
        assert_eq!(
            s.parked_stops[0].announce_url,
            "https://tracker.example/announce"
        );

        // Distinct trackers beyond 8 evict the oldest entries.
        for i in 1..=10u64 {
            s.push_parked_stop(make(&format!("https://t{i}.example/announce"), i));
        }
        assert_eq!(s.parked_stops.len(), 8);
        let urls: Vec<&str> = s
            .parked_stops
            .iter()
            .map(|p| p.announce_url.as_str())
            .collect();
        assert_eq!(
            urls,
            vec![
                "https://t3.example/announce",
                "https://t4.example/announce",
                "https://t5.example/announce",
                "https://t6.example/announce",
                "https://t7.example/announce",
                "https://t8.example/announce",
                "https://t9.example/announce",
                "https://t10.example/announce",
            ]
        );
    }

    #[tokio::test]
    async fn announce_outcome_blocks_strict_whitelist_http_and_udp_and_redacts_reqwest_errors() {
        let http = Client::builder().no_proxy().build().unwrap();
        for url in [
            "https://landof.tv./0123456789abcdef0123456789abcdef/announce",
            "udp://landof.tv.:1337/announce",
            "https://broadcasthe.net./announce?passkey=TOPSECRET",
        ] {
            let err = announce_outcome_with_guard(
                &http,
                &AnnounceParams {
                    announce_url: url.to_string(),
                    ..Default::default()
                },
                Duration::from_secs(2),
                false,
                None,
                None,
                "Monarr/0.1.0",
            )
            .await
            .unwrap_err();
            assert!(
                matches!(err, MonarrError::Policy(_)),
                "expected Policy error for {url}, got: {err:?}"
            );
        }

        // Bind then immediately drop a loopback TCP listener to obtain a guaranteed closed port.
        let closed_port = {
            let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            l.local_addr().unwrap().port()
        };
        let err = announce_outcome_with_guard(
            &http,
            &AnnounceParams {
                announce_url: format!(
                    "http://127.0.0.1:{closed_port}/0123456789abcdef0123456789abcdef/announce?passkey=SECRET99"
                ),
                ..Default::default()
            },
            Duration::from_secs(2),
            false,
            None,
            None,
            "Monarr/0.1.0",
        )
        .await
        .unwrap_err();
        let msg = err.to_string();
        assert!(
            !msg.contains("0123456789abcdef") && !msg.contains("SECRET99"),
            "reqwest transport error leaked passkey/secret: {msg}"
        );
    }

    #[test]
    fn bep12_tier_shuffle_preserves_tier_precedence_and_switch_resets_intervals() {
        use rand::SeedableRng;
        let tiers = vec![
            vec![
                "https://t0-a.example/announce".to_string(),
                "https://t0-b.example/announce".to_string(),
                "https://t0-c.example/announce".to_string(),
            ],
            vec![
                "https://t1-a.example/announce".to_string(),
                "https://t1-b.example/announce".to_string(),
            ],
        ];
        let mut rng = rand::rngs::StdRng::seed_from_u64(42);
        let shuffled = shuffle_bep12_tiers_with_rng(&tiers, &mut rng);
        assert_eq!(shuffled.len(), 2);
        assert_eq!(shuffled[0].len(), 3);
        assert_eq!(shuffled[1].len(), 2);
        assert!(shuffled[0].iter().all(|u| u.contains("t0-")));
        assert!(shuffled[1].iter().all(|u| u.contains("t1-")));

        let mut s = TrackerSession::new(false);
        s.interval_secs = 3600;
        s.min_interval_secs = 420;
        s.reset_for_tracker_switch("https://t1-a.example/announce", false);
        assert_eq!(s.interval_secs, 1800);
        assert_eq!(s.min_interval_secs, 60);
    }

    #[tokio::test]
    async fn udp_announce_handles_8kib_reply_ignores_short_packets_and_caches_conn_id() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let server = UdpSocket::bind("[::1]:0").await.unwrap();
        let addr = server.local_addr().unwrap();
        let connect_count = Arc::new(AtomicUsize::new(0));
        let cc = Arc::clone(&connect_count);

        let srv_task = tokio::spawn(async move {
            let mut buf = [0u8; 512];
            let conn_id: u64 = 0xDEAD_BEEF_CAFE_0001;
            for _ in 0..3 {
                let Ok(Ok((n, peer))) =
                    tokio::time::timeout(Duration::from_secs(3), server.recv_from(&mut buf)).await
                else {
                    break;
                };
                if n < 16 {
                    continue;
                }
                let action = u32::from_be_bytes(buf[8..12].try_into().unwrap());
                let tx_id = u32::from_be_bytes(buf[12..16].try_into().unwrap());
                if action == 0 {
                    cc.fetch_add(1, Ordering::SeqCst);
                    // Send a <8-byte garbage packet first; client MUST ignore it and wait for valid reply.
                    let _ = server.send_to(&[0x01, 0x02, 0x03], peer).await;
                    let mut resp = [0u8; 16];
                    resp[0..4].copy_from_slice(&0u32.to_be_bytes());
                    resp[4..8].copy_from_slice(&tx_id.to_be_bytes());
                    resp[8..16].copy_from_slice(&conn_id.to_be_bytes());
                    let _ = server.send_to(&resp, peer).await;
                } else if action == 1 {
                    // Build a >2048 B IPv6 announce response (200 IPv6 peers = 20 + 3600 = 3620 B).
                    let _ = server.send_to(&[0xFF; 4], peer).await;
                    let mut resp = Vec::with_capacity(20 + 200 * 18);
                    resp.extend_from_slice(&1u32.to_be_bytes());
                    resp.extend_from_slice(&tx_id.to_be_bytes());
                    resp.extend_from_slice(&1800u32.to_be_bytes());
                    resp.extend_from_slice(&10u32.to_be_bytes());
                    resp.extend_from_slice(&190u32.to_be_bytes());
                    for i in 1u16..=200u16 {
                        let ip = Ipv6Addr::new(0x2001, 0x0db8, 0, 0, 0, 0, 0, i);
                        resp.extend_from_slice(&ip.octets());
                        resp.extend_from_slice(&(6000 + i).to_be_bytes());
                    }
                    let _ = server.send_to(&resp, peer).await;
                }
            }
        });

        let http = Client::builder().no_proxy().build().unwrap();
        let params = AnnounceParams {
            announce_url: format!("udp://[::1]:{}/announce", addr.port()),
            info_hash: [0x22; 20],
            peer_id: *b"-MN0100-123456789012",
            numwant: 200,
            ..Default::default()
        };
        let r1 = announce_with_guard(
            &http,
            &params,
            Duration::from_secs(2),
            false,
            None,
            None,
            "Monarr/0.1.0",
        )
        .await
        .unwrap();
        assert_eq!(r1.peers.len(), 200);

        // Second announce within 60s MUST reuse the cached connection_id (no second connect).
        let r2 = announce_with_guard(
            &http,
            &params,
            Duration::from_secs(2),
            false,
            None,
            None,
            "Monarr/0.1.0",
        )
        .await
        .unwrap();
        assert_eq!(r2.peers.len(), 200);
        assert_eq!(connect_count.load(Ordering::SeqCst), 1);
        srv_task.abort();
    }

    #[tokio::test]
    async fn http_429_and_503_retry_after_header_maps_to_after_secs() {
        use axum::{http::StatusCode, routing::get, Router};

        assert_eq!(parse_retry_after_secs("120"), Some(120));
        assert_eq!(parse_retry_after_secs("5"), Some(60));
        assert_eq!(parse_retry_after_secs("999999"), Some(86_400));

        let app = Router::new()
            .route(
                "/429",
                get(|| async {
                    (
                        StatusCode::TOO_MANY_REQUESTS,
                        [(axum::http::header::RETRY_AFTER, "300")],
                        "rate limited",
                    )
                }),
            )
            .route(
                "/503",
                get(|| async {
                    (
                        StatusCode::SERVICE_UNAVAILABLE,
                        [(axum::http::header::RETRY_AFTER, "180")],
                        "maintenance",
                    )
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let http = Client::builder().no_proxy().build().unwrap();
        for (path, expected_secs, expected_code) in [("/429", 300, 429), ("/503", 180, 503)] {
            let outcome = announce_outcome_with_guard(
                &http,
                &AnnounceParams {
                    announce_url: format!("http://127.0.0.1:{}{path}", addr.port()),
                    ..Default::default()
                },
                Duration::from_secs(2),
                false,
                None,
                None,
                "Monarr/0.1.0",
            )
            .await
            .unwrap();
            match outcome {
                AnnounceOutcome::Failure(f) => {
                    assert_eq!(f.http_status, Some(expected_code));
                    assert_eq!(f.retry, TrackerRetryDirective::AfterSecs(expected_secs));
                    assert!(f.tracker_directed);
                }
                other => panic!("expected Failure with Retry-After, got {other:?}"),
            }
        }
        srv.abort();
    }

    #[test]
    fn derive_http_scrape_url_follows_bep48_and_rejects_nonconforming() {
        assert_eq!(
            derive_http_scrape_url("https://tracker.example/announce").as_deref(),
            Some("https://tracker.example/scrape")
        );
        assert_eq!(
            derive_http_scrape_url("https://tracker.example/announce.php?passkey=secret123")
                .as_deref(),
            Some("https://tracker.example/scrape.php?passkey=secret123")
        );
        assert_eq!(
            derive_http_scrape_url(
                "https://tracker.example/0123456789abcdef0123456789abcdef/announce"
            )
            .as_deref(),
            Some("https://tracker.example/0123456789abcdef0123456789abcdef/scrape")
        );
        assert_eq!(
            derive_http_scrape_url(
                "http://tracker.example:8080/0123456789abcdef0123456789abcdef/announce.php?k=1#frag"
            )
            .as_deref(),
            Some("http://tracker.example:8080/0123456789abcdef0123456789abcdef/scrape.php?k=1")
        );

        for non_conforming in [
            "https://tracker.example/tracker.php",
            "https://tracker.example/announce/",
            "https://tracker.example/announce/extra",
            "https://tracker.example/my-announce",
            "https://tracker.example",
            "udp://tracker.example:1337/announce",
            "not a url",
        ] {
            assert_eq!(
                derive_http_scrape_url(non_conforming),
                None,
                "expected None for {non_conforming}"
            );
        }
    }

    #[tokio::test]
    async fn http_scrape_bep48_success_body_cap_policy_and_passkey_non_leakage() {
        use axum::{extract::RawQuery, http::StatusCode, routing::get, Router};
        use std::collections::BTreeMap;
        use std::sync::{Arc, Mutex};
        use tokio::net::TcpListener;

        let target_hash: [u8; 20] =
            *b"\x12\x34\x56\x78\x9a\xbc\xde\xf0\x11\x22\x33\x44\x55\x66\x77\x88\x99\xaa\xbb\xcc";
        let captured_query: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let cq = Arc::clone(&captured_query);

        let app = Router::new()
            .route(
                "/scrape",
                get(move |RawQuery(q): RawQuery| {
                    let cq = Arc::clone(&cq);
                    async move {
                        *cq.lock().unwrap() = q;
                        let mut counts = BTreeMap::new();
                        counts.insert(b"complete".to_vec(), BencodeValue::Int(42));
                        counts.insert(b"downloaded".to_vec(), BencodeValue::Int(1337));
                        counts.insert(b"incomplete".to_vec(), BencodeValue::Int(7));
                        let mut files = BTreeMap::new();
                        files.insert(target_hash.to_vec(), BencodeValue::Dict(counts));
                        let mut root = BTreeMap::new();
                        root.insert(b"files".to_vec(), BencodeValue::Dict(files));
                        BencodeValue::Dict(root).encode()
                    }
                }),
            )
            .route(
                "/0123456789abcdef0123456789abcdef/scrape",
                get({
                    let cq = Arc::clone(&captured_query);
                    move |RawQuery(q): RawQuery| {
                        let cq = Arc::clone(&cq);
                        async move {
                            *cq.lock().unwrap() = q;
                            let mut counts = BTreeMap::new();
                            counts.insert(b"complete".to_vec(), BencodeValue::Int(42));
                            counts.insert(b"downloaded".to_vec(), BencodeValue::Int(1337));
                            counts.insert(b"incomplete".to_vec(), BencodeValue::Int(7));
                            let mut files = BTreeMap::new();
                            files.insert(target_hash.to_vec(), BencodeValue::Dict(counts));
                            let mut root = BTreeMap::new();
                            root.insert(b"files".to_vec(), BencodeValue::Dict(files));
                            BencodeValue::Dict(root).encode()
                        }
                    }
                }),
            )
            .route(
                "/big/scrape",
                get(|| async { vec![b'x'; MAX_SCRAPE_RESPONSE_BYTES + 1024] }),
            )
            .route(
                "/fail/scrape",
                get(|| async {
                    let mut root = BTreeMap::new();
                    root.insert(
                        b"failure reason".to_vec(),
                        BencodeValue::Bytes(b"scrape disabled".to_vec()),
                    );
                    (StatusCode::OK, BencodeValue::Dict(root).encode())
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let cfg = BtNativeConfig {
            ssrf_mitigation: false,
            ..Default::default()
        };
        let http = Client::builder().no_proxy().build().unwrap();

        // Public BEP-48 scrape works under both default and bt-public-discovery builds.
        let pub_stats = scrape_torrent_with_guard(
            &http,
            &[format!("http://{addr}/announce")],
            target_hash,
            false,
            &cfg,
            Duration::from_secs(5),
        )
        .await
        .unwrap();
        assert_eq!(pub_stats.tracker_host, "127.0.0.1");
        assert_eq!(pub_stats.complete, 42);
        assert_eq!(pub_stats.downloaded, 1337);
        assert_eq!(pub_stats.incomplete, 7);
        let pub_q = captured_query.lock().unwrap().clone().unwrap_or_default();
        assert!(pub_q.contains("info_hash="));

        // Passkey-bearing private scrape succeeds normally and is quarantined under bt-public-discovery.
        let ann_url = format!(
            "http://{addr}/0123456789abcdef0123456789abcdef/announce?passkey=SUPERSECRET999"
        );
        let passkey_res = scrape_torrent_with_guard(
            &http,
            &[ann_url],
            target_hash,
            false,
            &cfg,
            Duration::from_secs(5),
        )
        .await;
        if crate::PUBLIC_DISCOVERY_COMPILED {
            let err = passkey_res.unwrap_err();
            assert!(matches!(err, MonarrError::Policy(_)));
            assert!(!err.to_string().contains("SUPERSECRET999"));
            assert!(!err.to_string().contains("0123456789abcdef"));
        } else {
            let stats = passkey_res.unwrap();
            assert_eq!(stats.tracker_host, "127.0.0.1");
            assert_eq!(stats.complete, 42);
            assert_eq!(stats.downloaded, 1337);
            assert_eq!(stats.incomplete, 7);
            let q = captured_query.lock().unwrap().clone().unwrap_or_default();
            assert!(q.contains("passkey=SUPERSECRET999"));
            assert!(q.contains("info_hash="));
        }

        // 256 KiB cap rejects oversized scrape payload.
        let big_err = scrape_torrent_with_guard(
            &http,
            &[format!("http://{addr}/big/announce")],
            target_hash,
            false,
            &cfg,
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
        assert!(
            big_err.to_string().contains("262144 bytes"),
            "unexpected big error: {big_err}"
        );

        // Tracker bencoded failure reason surfaced cleanly without passkey leakage.
        let fail_err = scrape_torrent_with_guard(
            &http,
            &[format!("http://{addr}/fail/announce")],
            target_hash,
            false,
            &cfg,
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
        assert!(fail_err.to_string().contains("scrape disabled"));

        let fail_passkey_err = scrape_torrent_with_guard(
            &http,
            &[format!(
                "http://{addr}/fail/announce?passkey=SECRET_SHOULD_NOT_LEAK"
            )],
            target_hash,
            false,
            &cfg,
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
        let fail_msg = fail_passkey_err.to_string();
        if !crate::PUBLIC_DISCOVERY_COMPILED {
            assert!(fail_msg.contains("scrape disabled"));
        }
        assert!(!fail_msg.contains("SECRET_SHOULD_NOT_LEAK"));

        // Closed port error must never leak query or path passkey.
        let closed_port = {
            let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
            l.local_addr().unwrap().port()
        };
        let conn_err = scrape_torrent_with_guard(
            &http,
            &[format!(
                "http://127.0.0.1:{closed_port}/0123456789abcdef0123456789abcdef/announce?passkey=TOPSECRET888"
            )],
            target_hash,
            false,
            &cfg,
            Duration::from_secs(3),
        )
        .await
        .unwrap_err();
        let conn_msg = conn_err.to_string();
        assert!(
            !conn_msg.contains("TOPSECRET888") && !conn_msg.contains("0123456789abcdef"),
            "scrape transport error leaked passkey: {conn_msg}"
        );

        // Policy & SSRF guards enforced fail-closed.
        let ssrf_cfg = BtNativeConfig {
            ssrf_mitigation: true,
            ..Default::default()
        };
        let ssrf_err = scrape_torrent_with_guard(
            &http,
            &[format!("http://{addr}/announce")],
            target_hash,
            false,
            &ssrf_cfg,
            Duration::from_secs(3),
        )
        .await
        .unwrap_err();
        assert!(matches!(ssrf_err, MonarrError::Policy(_)));

        let blocked_cfg = BtNativeConfig {
            ssrf_mitigation: false,
            blocked_trackers: vec!["evil.example".into()],
            ..Default::default()
        };
        let blocked_err = scrape_torrent_with_guard(
            &http,
            &["https://sub.evil.example./announce?passkey=PK123".into()],
            target_hash,
            false,
            &blocked_cfg,
            Duration::from_secs(3),
        )
        .await
        .unwrap_err();
        assert!(matches!(blocked_err, MonarrError::Policy(_)));
        assert!(!blocked_err.to_string().contains("PK123"));

        srv.abort();
    }

    #[tokio::test]
    async fn udp_scrape_bep15_roundtrip_error_and_proxy_kill_switch() {
        let target_hash = [0xAB; 20];
        let sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = sock.local_addr().unwrap();

        let srv = tokio::spawn(async move {
            let mut buf = [0u8; 256];
            let conn_id: u64 = 0xCAFE_BABE_1234_5678;
            for _ in 0..4 {
                let Ok(Ok((n, peer))) =
                    tokio::time::timeout(Duration::from_secs(3), sock.recv_from(&mut buf)).await
                else {
                    break;
                };
                if n < 16 {
                    continue;
                }
                let action = u32::from_be_bytes(buf[8..12].try_into().unwrap());
                let tx_id = &buf[12..16];
                if action == 0 {
                    let mut resp = [0u8; 16];
                    resp[0..4].copy_from_slice(&0u32.to_be_bytes());
                    resp[4..8].copy_from_slice(tx_id);
                    resp[8..16].copy_from_slice(&conn_id.to_be_bytes());
                    let _ = sock.send_to(&resp, peer).await;
                } else if action == 2 && n == 36 {
                    let req_cid = u64::from_be_bytes(buf[0..8].try_into().unwrap());
                    assert_eq!(req_cid, conn_id);
                    assert_eq!(&buf[16..36], &target_hash);
                    let mut resp = [0u8; 20];
                    resp[0..4].copy_from_slice(&2u32.to_be_bytes());
                    resp[4..8].copy_from_slice(tx_id);
                    resp[8..12].copy_from_slice(&19u32.to_be_bytes()); // complete / seeders
                    resp[12..16].copy_from_slice(&500u32.to_be_bytes()); // downloaded
                    resp[16..20].copy_from_slice(&4u32.to_be_bytes()); // incomplete / leechers
                    let _ = sock.send_to(&resp, peer).await;
                }
            }
        });

        let http = Client::builder().no_proxy().build().unwrap();
        let cfg = BtNativeConfig {
            ssrf_mitigation: false,
            ..Default::default()
        };
        let stats = scrape_torrent_with_guard(
            &http,
            &[format!("udp://{addr}/announce")],
            target_hash,
            false,
            &cfg,
            Duration::from_secs(5),
        )
        .await
        .unwrap();
        assert_eq!(stats.tracker_host, "127.0.0.1");
        assert_eq!(stats.complete, 19);
        assert_eq!(stats.downloaded, 500);
        assert_eq!(stats.incomplete, 4);

        // Proxy kill-switch must fail closed on UDP scrape.
        let proxy_cfg = BtNativeConfig {
            ssrf_mitigation: false,
            proxy_url: Some("socks5h://127.0.0.1:1080".into()),
            ..Default::default()
        };
        let proxy_err = scrape_torrent_with_guard(
            &http,
            &[format!("udp://{addr}/announce")],
            target_hash,
            false,
            &proxy_cfg,
            Duration::from_secs(2),
        )
        .await
        .unwrap_err();
        assert!(matches!(proxy_err, MonarrError::Policy(_)));
        assert!(proxy_err.to_string().contains("proxy_url"));

        srv.abort();

        // BEP-15 action=3 error packet must surface cleanly without leaking secrets.
        let err_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let err_addr = err_sock.local_addr().unwrap();
        let err_srv = tokio::spawn(async move {
            let mut buf = [0u8; 256];
            for _ in 0..2 {
                let Ok(Ok((n, peer))) =
                    tokio::time::timeout(Duration::from_secs(3), err_sock.recv_from(&mut buf))
                        .await
                else {
                    break;
                };
                if n < 16 {
                    continue;
                }
                let action = u32::from_be_bytes(buf[8..12].try_into().unwrap());
                let tx_id = &buf[12..16];
                if action == 0 {
                    let mut resp = [0u8; 16];
                    resp[0..4].copy_from_slice(&0u32.to_be_bytes());
                    resp[4..8].copy_from_slice(tx_id);
                    resp[8..16].copy_from_slice(&0x1234u64.to_be_bytes());
                    let _ = err_sock.send_to(&resp, peer).await;
                } else if action == 2 {
                    let msg = b"scrape unsupported for info_hash";
                    let mut pkt = Vec::with_capacity(8 + msg.len());
                    pkt.extend_from_slice(&3u32.to_be_bytes());
                    pkt.extend_from_slice(tx_id);
                    pkt.extend_from_slice(msg);
                    let _ = err_sock.send_to(&pkt, peer).await;
                }
            }
        });
        let err_res = scrape_torrent_with_guard(
            &http,
            &[format!("udp://{err_addr}/announce")],
            target_hash,
            false,
            &cfg,
            Duration::from_secs(2),
        )
        .await
        .unwrap_err();
        assert!(
            err_res
                .to_string()
                .contains("scrape unsupported for info_hash"),
            "unexpected udp scrape error: {err_res}"
        );
        err_srv.abort();
    }

    #[test]
    fn plan_announce_suppresses_duplicate_started_for_active_session() {
        let mut session = TrackerSession::new(false);
        let now = Instant::now();
        let first = session
            .plan_announce(AnnounceEvent::Started, 4096, false, now, true)
            .expect("initial started must be planned");
        assert_eq!(first.uploaded, 0);
        assert_eq!(first.downloaded, 0);

        let ok = AnnounceResponse {
            interval: 1800,
            min_interval: Some(60),
            complete: Some(1),
            incomplete: Some(1),
            peers: Vec::new(),
            warning_message: None,
            tracker_id: None,
        };
        session.commit_announce_success("https://tracker.example/announce", &first, &ok, 10, now);
        session.record_uploaded(2048);
        session.record_downloaded(4096);

        assert!(session.session_started);
        assert!(session
            .plan_announce(AnnounceEvent::Started, 0, true, now, true)
            .is_none());
        assert_eq!(
            session.next_due_event(now + Duration::from_secs(1800)),
            Some(AnnounceEvent::None)
        );
    }

    #[test]
    fn commit_announce_success_does_not_clamp_large_min_interval_to_7200() {
        let mut session = TrackerSession::new(false);
        let now = Instant::now();
        let p = session
            .plan_announce(AnnounceEvent::Started, 1024, false, now, true)
            .unwrap();
        let resp = AnnounceResponse {
            interval: 1800,
            min_interval: Some(10_800),
            complete: Some(3),
            incomplete: Some(1),
            peers: Vec::new(),
            warning_message: None,
            tracker_id: None,
        };
        session.commit_announce_success("https://tracker.example/announce", &p, &resp, 5, now);

        assert_eq!(session.min_interval_secs, 10_800);
        assert_eq!(session.interval_secs, 10_800);
        assert!(session
            .plan_announce(
                AnnounceEvent::None,
                1024,
                false,
                now + Duration::from_secs(9_000),
                false,
            )
            .is_none());
        assert!(session
            .plan_announce(
                AnnounceEvent::None,
                1024,
                false,
                now + Duration::from_secs(10_800),
                false,
            )
            .is_some());
    }

    #[tokio::test]
    async fn announce_outcome_with_policy_enforces_blocked_trackers_whitelist_socks5_retry_after_and_uppercase_schemes(
    ) {
        use axum::{routing::get, Router};
        use std::collections::BTreeMap;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let ok_bencode = {
            let mut d = BTreeMap::new();
            d.insert(b"interval".to_vec(), BencodeValue::Int(900));
            d.insert(b"peers".to_vec(), BencodeValue::Bytes(vec![]));
            BencodeValue::Dict(d).encode()
        };
        let ok_bencode_http = ok_bencode.clone();
        let ok_bencode_scrape = {
            let hash = [0x55u8; 20];
            let mut counts = BTreeMap::new();
            counts.insert(b"complete".to_vec(), BencodeValue::Int(7));
            counts.insert(b"downloaded".to_vec(), BencodeValue::Int(11));
            counts.insert(b"incomplete".to_vec(), BencodeValue::Int(2));
            let mut files = BTreeMap::new();
            files.insert(hash.to_vec(), BencodeValue::Dict(counts));
            let mut root = BTreeMap::new();
            root.insert(b"files".to_vec(), BencodeValue::Dict(files));
            BencodeValue::Dict(root).encode()
        };

        let app = Router::new()
            .route(
                "/announce",
                get(move || {
                    let body = ok_bencode_http.clone();
                    async move { body }
                }),
            )
            .route(
                "/scrape",
                get(move || {
                    let body = ok_bencode_scrape.clone();
                    async move { body }
                }),
            );
        let http_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let http_addr = http_listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(http_listener, app).await;
        });

        // Uppercase HTTP:// announce and scrape must succeed.
        let http = Client::builder().no_proxy().build().unwrap();
        let open_cfg = BtNativeConfig {
            ssrf_mitigation: false,
            ..Default::default()
        };
        let upper_http_res = announce_outcome_with_policy(
            &http,
            &AnnounceParams {
                announce_url: format!("HTTP://{http_addr}/announce"),
                ..Default::default()
            },
            &open_cfg,
            Duration::from_secs(3),
            false,
            None,
            None,
            "Monarr/0.1.0",
        )
        .await
        .unwrap();
        assert!(matches!(upper_http_res, AnnounceOutcome::Ok(_)));

        let upper_scrape = scrape_torrent_with_guard(
            &http,
            &[format!("HTTP://{http_addr}/announce")],
            [0x55u8; 20],
            false,
            &open_cfg,
            Duration::from_secs(3),
        )
        .await
        .unwrap();
        assert_eq!(upper_scrape.complete, 7);

        // Uppercase UDP:// announce and scrape must succeed.
        let udp_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let udp_addr = udp_sock.local_addr().unwrap();
        tokio::spawn(async move {
            let mut buf = [0u8; 256];
            for _ in 0..4 {
                let Ok(Ok((n, peer))) =
                    tokio::time::timeout(Duration::from_secs(3), udp_sock.recv_from(&mut buf))
                        .await
                else {
                    break;
                };
                if n < 16 {
                    continue;
                }
                let action = u32::from_be_bytes(buf[8..12].try_into().unwrap());
                let tx = &buf[12..16];
                if action == 0 {
                    let mut conn = [0u8; 16];
                    conn[0..4].copy_from_slice(&0u32.to_be_bytes());
                    conn[4..8].copy_from_slice(tx);
                    conn[8..16].copy_from_slice(&0x5566u64.to_be_bytes());
                    let _ = udp_sock.send_to(&conn, peer).await;
                } else if action == 1 {
                    let mut ann = vec![0u8; 20];
                    ann[0..4].copy_from_slice(&1u32.to_be_bytes());
                    ann[4..8].copy_from_slice(tx);
                    ann[8..12].copy_from_slice(&900u32.to_be_bytes());
                    ann[12..16].copy_from_slice(&1u32.to_be_bytes());
                    ann[16..20].copy_from_slice(&4u32.to_be_bytes());
                    let _ = udp_sock.send_to(&ann, peer).await;
                } else if action == 2 {
                    let mut scr = vec![0u8; 20];
                    scr[0..4].copy_from_slice(&2u32.to_be_bytes());
                    scr[4..8].copy_from_slice(tx);
                    scr[8..12].copy_from_slice(&9u32.to_be_bytes());
                    scr[12..16].copy_from_slice(&20u32.to_be_bytes());
                    scr[16..20].copy_from_slice(&1u32.to_be_bytes());
                    let _ = udp_sock.send_to(&scr, peer).await;
                }
            }
        });
        let upper_udp_res = announce_outcome_with_policy(
            &http,
            &AnnounceParams {
                announce_url: format!("UDP://{udp_addr}/announce"),
                ..Default::default()
            },
            &open_cfg,
            Duration::from_secs(3),
            false,
            None,
            None,
            "Monarr/0.1.0",
        )
        .await
        .unwrap();
        assert!(matches!(upper_udp_res, AnnounceOutcome::Ok(_)));

        let upper_udp_scrape = scrape_torrent_with_guard(
            &http,
            &[format!("UDP://{udp_addr}/announce")],
            [0x55u8; 20],
            false,
            &open_cfg,
            Duration::from_secs(3),
        )
        .await
        .unwrap();
        assert_eq!(upper_udp_scrape.complete, 9);

        // Uppercase HTTPS://landof.tv. is still blocked when strict whitelist is enabled.
        let strict_btn = announce_outcome_with_policy(
            &http,
            &AnnounceParams {
                announce_url: "HTTPS://landof.tv./announce".into(),
                ..Default::default()
            },
            &open_cfg,
            Duration::from_secs(3),
            false,
            None,
            None,
            "Monarr/0.1.0",
        )
        .await
        .unwrap_err();
        assert!(matches!(strict_btn, MonarrError::Policy(_)));

        // blocked_trackers enforced directly.
        let blocked_cfg = BtNativeConfig {
            ssrf_mitigation: false,
            blocked_trackers: vec!["blocked.example".into()],
            ..Default::default()
        };
        let blocked_err = announce_outcome_with_policy(
            &http,
            &AnnounceParams {
                announce_url: "https://sub.blocked.example/announce".into(),
                ..Default::default()
            },
            &blocked_cfg,
            Duration::from_secs(3),
            false,
            None,
            None,
            "Monarr/0.1.0",
        )
        .await
        .unwrap_err();
        assert!(matches!(blocked_err, MonarrError::Policy(_)));

        // SOCKS5h mock for redirect policy, use_default_strict_whitelist=false, and 429/503 Retry-After.
        let socks_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let socks_addr = socks_listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut client, _)) = socks_listener.accept().await else {
                    break;
                };
                let ok_bencode = ok_bencode.clone();
                tokio::spawn(async move {
                    let mut g = [0u8; 3];
                    if client.read_exact(&mut g).await.is_err() {
                        return;
                    }
                    let _ = client.write_all(&[0x05, 0x00]).await;
                    let mut hdr = [0u8; 4];
                    if client.read_exact(&mut hdr).await.is_err() {
                        return;
                    }
                    if hdr[3] == 0x03 {
                        let mut l = [0u8; 1];
                        let _ = client.read_exact(&mut l).await;
                        let mut b = vec![0u8; l[0] as usize + 2];
                        let _ = client.read_exact(&mut b).await;
                    }
                    let _ = client
                        .write_all(&[0x05, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                        .await;
                    let mut req_buf = [0u8; 1024];
                    let n = client.read(&mut req_buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&req_buf[..n]);
                    if req.starts_with("GET /redir-blocked") {
                        let _ = client
                            .write_all(b"HTTP/1.1 302 Found\r\nLocation: http://sub.blocked.example/announce\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                            .await;
                    } else if req.starts_with("GET /429") {
                        let _ = client
                            .write_all(b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 240\r\nContent-Length: 4\r\nConnection: close\r\n\r\nslow")
                            .await;
                    } else if req.starts_with("GET /503") {
                        let _ = client
                            .write_all(b"HTTP/1.1 503 Service Unavailable\r\nRetry-After: 5\r\nContent-Length: 4\r\nConnection: close\r\n\r\nbusy")
                            .await;
                    } else {
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            ok_bencode.len()
                        );
                        let _ = client.write_all(hdr.as_bytes()).await;
                        let _ = client.write_all(&ok_bencode).await;
                    }
                    let _ = client.shutdown().await;
                });
            }
        });
        let proxy_url = format!("socks5h://{socks_addr}");

        // Redirect to blocked_trackers over SOCKS5 fails closed.
        let redir_err = announce_outcome_with_policy(
            &http,
            &AnnounceParams {
                announce_url: "http://good.example/redir-blocked".into(),
                ..Default::default()
            },
            &blocked_cfg,
            Duration::from_secs(3),
            false,
            None,
            Some(&proxy_url),
            "Monarr/0.1.0",
        )
        .await
        .unwrap_err();
        assert!(matches!(redir_err, MonarrError::Policy(_)));

        // BTN remains immutably blocked even when use_default_strict_whitelist=false +
        // acknowledge_strict_whitelist_override=true; non-BTN strict-whitelist (passthepopcorn.me)
        // requires acknowledge_strict_whitelist_override=true before exemption takes effect.
        let unacked_whitelist_off_cfg = BtNativeConfig {
            ssrf_mitigation: false,
            use_default_strict_whitelist: false,
            acknowledge_strict_whitelist_override: false,
            ..Default::default()
        };
        assert!(matches!(
            announce_outcome_with_policy(
                &http,
                &AnnounceParams {
                    announce_url: "http://passthepopcorn.me/announce".into(),
                    ..Default::default()
                },
                &unacked_whitelist_off_cfg,
                Duration::from_secs(3),
                false,
                None,
                Some(&proxy_url),
                "Monarr/0.1.0",
            )
            .await,
            Err(MonarrError::Policy(_))
        ));

        let allow_whitelist_off_cfg = BtNativeConfig {
            ssrf_mitigation: false,
            use_default_strict_whitelist: false,
            acknowledge_strict_whitelist_override: true,
            ..Default::default()
        };
        assert!(matches!(
            announce_outcome_with_policy(
                &http,
                &AnnounceParams {
                    announce_url: "http://landof.tv/announce".into(),
                    ..Default::default()
                },
                &allow_whitelist_off_cfg,
                Duration::from_secs(3),
                false,
                None,
                Some(&proxy_url),
                "Monarr/0.1.0",
            )
            .await,
            Err(MonarrError::Policy(_))
        ));

        let allowed_res = announce_outcome_with_policy(
            &http,
            &AnnounceParams {
                announce_url: "http://passthepopcorn.me/announce".into(),
                ..Default::default()
            },
            &allow_whitelist_off_cfg,
            Duration::from_secs(3),
            false,
            None,
            Some(&proxy_url),
            "Monarr/0.1.0",
        )
        .await;
        #[cfg(not(feature = "bt-public-discovery"))]
        assert!(matches!(allowed_res.unwrap(), AnnounceOutcome::Ok(_)));
        #[cfg(feature = "bt-public-discovery")]
        assert!(
            matches!(
                allowed_res,
                Err(MonarrError::Policy(ref msg)) if msg.contains("hard-blocked")
            ),
            "expected quarantine error under bt-public-discovery"
        );

        // SOCKS5 429 and 503 honor Retry-After (clamped to >=60).
        for (path, expected_code, expected_secs) in [("/429", 429, 240), ("/503", 503, 60)] {
            let outcome = announce_outcome_with_policy(
                &http,
                &AnnounceParams {
                    announce_url: format!("http://tracker.example{path}"),
                    ..Default::default()
                },
                &open_cfg,
                Duration::from_secs(3),
                false,
                None,
                Some(&proxy_url),
                "Monarr/0.1.0",
            )
            .await
            .unwrap();
            match outcome {
                AnnounceOutcome::Failure(f) => {
                    assert_eq!(f.http_status, Some(expected_code));
                    assert_eq!(f.retry, TrackerRetryDirective::AfterSecs(expected_secs));
                    assert!(f.tracker_directed);
                }
                other => panic!("expected Failure with Retry-After, got {other:?}"),
            }
        }
    }
}
