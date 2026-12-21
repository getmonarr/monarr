use crate::client::{PlexClient, PlexSessionSummary};
use crate::sync::PlexSyncReport;
use chrono::{DateTime, Utc};
use futures::StreamExt;
use monarr_core::{EventBus, MonarrError, MonarrEvent, Result};
use monarr_db::Database;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

/// Maximum age of `PlexLiveState::last_sessions_at` before active streams are treated as stale
/// and no longer defer background maintenance.
pub const PLEX_SESSIONS_STALE_SECS: i64 = 300;
// Completion needs stronger evidence than routine maintenance. Never join
// observations separated by more than two default polling intervals.
const COMPLETION_FRESHNESS: Duration = Duration::from_secs(60);
const COMPLETION_SPAN: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum PlexHealth {
    Unconfigured,
    Connected {
        machine_id: String,
        version: Option<String>,
        friendly_name: Option<String>,
        latency_ms: u64,
    },
    Degraded {
        consecutive_failures: u32,
        last_error: String,
        next_retry_at: Option<DateTime<Utc>>,
    },
    AuthFailed {
        last_error: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlexLiveState {
    pub health: PlexHealth,
    pub active_sessions: Vec<PlexSessionSummary>,
    pub last_sync: Option<PlexSyncReport>,
    pub last_sessions_at: Option<DateTime<Utc>>,
    #[serde(skip)]
    pub(crate) completed_polls: Option<(Instant, Instant)>,
}

impl Default for PlexLiveState {
    fn default() -> Self {
        Self {
            health: PlexHealth::Unconfigured,
            active_sessions: Vec::new(),
            last_sync: None,
            last_sessions_at: None,
            completed_polls: None,
        }
    }
}

fn completed_identity(rows: &[PlexSessionSummary]) -> Option<(&str, &str, u64)> {
    let [s] = rows else { return None };
    (!s.session_key.trim().is_empty()
        && !s.rating_key.trim().is_empty()
        && s.state == "playing"
        && s.decision == "Direct Play"
        && !s.is_transcode
        && s.transcode_detail.is_none()
        && s.duration_ms > 0
        && s.view_offset_ms == s.duration_ms)
        .then_some((&s.session_key, &s.rating_key, s.duration_ms))
}

impl PlexLiveState {
    pub(crate) fn record_sessions(
        &mut self,
        rows: &[PlexSessionSummary],
        explicit_direct_play: bool,
        received: Instant,
    ) {
        let current = completed_identity(rows);
        self.completed_polls = if explicit_direct_play && current.is_some() {
            let first = self
                .completed_polls
                .filter(|(_, previous)| {
                    current == completed_identity(&self.active_sessions)
                        && received
                            .checked_duration_since(*previous)
                            .is_some_and(|gap| gap <= COMPLETION_FRESHNESS)
                })
                .map_or(received, |(first, _)| first);
            Some((first, received))
        } else {
            None
        };
        self.active_sessions = rows.to_vec();
        self.last_sessions_at = Some(Utc::now());
    }

    pub(crate) fn completed_direct_play(&self, observer_since: i64) -> bool {
        let (Some((first, last)), Some(at)) = (self.completed_polls, self.last_sessions_at) else {
            return false;
        };
        observer_since > 0
            && at.timestamp_micros() >= observer_since
            && Utc::now()
                .signed_duration_since(at)
                .to_std()
                .is_ok_and(|age| age <= COMPLETION_FRESHNESS)
            && Instant::now()
                .checked_duration_since(last)
                .is_some_and(|age| age <= COMPLETION_FRESHNESS)
            && last.duration_since(first) >= COMPLETION_SPAN
            && completed_identity(&self.active_sessions).is_some()
    }
}

pub fn backoff_secs_for_failures(consecutive_failures: u32) -> u64 {
    match consecutive_failures {
        0 => 0,
        1 => 5,
        2 => 15,
        3 => 60,
        _ => 300,
    }
}

pub async fn refresh_sessions_once(
    client: &PlexClient,
    db: &Database,
    live: &Arc<RwLock<PlexLiveState>>,
    events: &EventBus,
    mask_usernames: bool,
    include_ips: bool,
) -> Result<Vec<PlexSessionSummary>> {
    let (mut sessions, explicit_direct_play) = client
        .session_poll(mask_usernames, include_ips)
        .await
        .inspect_err(|_| {
            live.write()
                .unwrap_or_else(|e| e.into_inner())
                .completed_polls = None;
        })?;
    let received = Instant::now();
    if !sessions.is_empty() {
        let mut rating_keys: Vec<String> = Vec::with_capacity(sessions.len() * 2);
        for s in &sessions {
            if !s.rating_key.trim().is_empty() {
                rating_keys.push(s.rating_key.clone());
            }
            if let Some(pk) = s
                .parent_rating_key
                .as_ref()
                .filter(|k| !k.trim().is_empty())
            {
                rating_keys.push(pk.clone());
            }
        }
        rating_keys.sort();
        rating_keys.dedup();
        let cat_by_rk = db
            .resolve_plex_catalog_ids_by_rating_keys(&rating_keys)
            .await
            .unwrap_or_default();
        for s in &mut sessions {
            s.catalog_item_id = cat_by_rk
                .get(&s.rating_key)
                .or_else(|| {
                    s.parent_rating_key
                        .as_ref()
                        .and_then(|pk| cat_by_rk.get(pk))
                })
                .cloned();
        }
    }

    let prev_count = {
        let g = live.read().unwrap_or_else(|e| e.into_inner());
        g.active_sessions.len()
    };
    let transcode_count = sessions.iter().filter(|s| s.is_transcode).count();
    let summaries: Vec<String> = sessions
        .iter()
        .map(|s| {
            let label = match (&s.grandparent_title, &s.title) {
                (Some(gp), t) => format!("{gp} — {t}"),
                (None, t) => t.clone(),
            };
            format!("{} ({}, {})", label, s.user, s.decision)
        })
        .collect();

    {
        let mut g = live.write().unwrap_or_else(|e| e.into_inner());
        g.record_sessions(&sessions, explicit_direct_play, received);
    }

    if !sessions.is_empty() || prev_count != 0 {
        events.publish(MonarrEvent::PlexSessionUpdated {
            active_count: sessions.len(),
            transcode_count,
            sessions_summary: summaries,
            at: Utc::now(),
        });
    }
    Ok(sessions)
}

fn redact_session_error(msg: &str) -> String {
    monarr_core::redact_audit_detail(&monarr_core::redact_embedded_urls(msg))
}

fn is_auth_policy_error(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    (lower.contains("authentication rejected")
        || lower.contains("sse rejected")
        || lower.contains("token rejected")
        || lower.contains("unauthorized")
        || lower.contains("forbidden")
        || lower.contains("http 401")
        || lower.contains("http 403"))
        && !lower.contains("byte cap")
        && !lower.contains("exceed")
}

pub fn mark_client_error(live: &Arc<RwLock<PlexLiveState>>, err: &MonarrError) -> u64 {
    mark_client_error_with_base(live, err, 0)
}

fn mark_client_error_with_base(
    live: &Arc<RwLock<PlexLiveState>>,
    err: &MonarrError,
    base_failures: u32,
) -> u64 {
    let mut g = live.write().unwrap_or_else(|e| e.into_inner());
    g.completed_polls = None;
    let sanitized = redact_session_error(&err.to_string());
    match err {
        MonarrError::Policy(msg) if is_auth_policy_error(msg) => {
            g.health = PlexHealth::AuthFailed {
                last_error: redact_session_error(msg),
            };
            g.active_sessions.clear();
            300
        }
        _ => {
            let prev_fail = match &g.health {
                PlexHealth::Degraded {
                    consecutive_failures,
                    ..
                } => (*consecutive_failures).max(base_failures),
                _ => base_failures,
            };
            let next_fail = prev_fail.saturating_add(1);
            let wait_secs = backoff_secs_for_failures(next_fail);
            let next_at = Utc::now() + chrono::Duration::seconds(wait_secs as i64);
            g.health = PlexHealth::Degraded {
                consecutive_failures: next_fail,
                last_error: sanitized,
                next_retry_at: Some(next_at),
            };
            g.active_sessions.clear();
            wait_secs
        }
    }
}

const SSE_READ_IDLE_TIMEOUT: Duration = Duration::from_secs(90);

/// Listen to Plex Server-Sent Events (`/:/eventsource/notifications`) and notify `on_activity`
/// whenever a playback or timeline notification arrives. Returns on disconnect/error.
pub async fn pump_plex_sse(
    client: &PlexClient,
    cancel: &CancellationToken,
    mut on_activity: impl FnMut(bool),
) -> Result<()> {
    let resp = client.open_event_stream().await?;
    let mut stream = resp.bytes_stream();
    let mut buf = Vec::<u8>::with_capacity(4096);

    loop {
        tokio::select! {
            _ = cancel.cancelled() => return Ok(()),
            chunk_timed = tokio::time::timeout(SSE_READ_IDLE_TIMEOUT, stream.next()) => {
                let chunk_opt = chunk_timed.map_err(|_| {
                    MonarrError::Network(format!(
                        "plex SSE read idle timed out after {}s; reconnecting",
                        SSE_READ_IDLE_TIMEOUT.as_secs()
                    ))
                })?;
                let Some(chunk_res) = chunk_opt else {
                    return Ok(());
                };
                let chunk = chunk_res.map_err(|e| {
                    MonarrError::Network(format!(
                        "plex SSE read error: {}",
                        monarr_kernel::redact_error(&e.without_url())
                    ))
                })?;
                buf.extend_from_slice(&chunk);
                if buf.len() > 256 * 1024 {
                    buf.clear();
                    return Err(MonarrError::Network(
                        "plex SSE frame exceeded 256 KiB buffer limit; reconnecting".into(),
                    ));
                }
                while let Some(pos) = buf.iter().position(|&b| b == b'\n') {
                    let line_bytes: Vec<u8> = buf.drain(..=pos).collect();
                    let line = String::from_utf8_lossy(&line_bytes);
                    let trimmed = line.trim();
                    if let Some(data) = trimmed.strip_prefix("data:") {
                        let d = data.trim();
                        let Ok(val) = serde_json::from_str::<Value>(d) else {
                            continue;
                        };
                        let container = val.get("NotificationContainer").unwrap_or(&val);
                        let notif_type = container
                            .get("type")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let has_play_sessions = container
                            .get("PlaySessionStateNotification")
                            .and_then(Value::as_array)
                            .is_some();
                        if notif_type == "playing" || has_play_sessions {
                            let is_stop = container
                                .get("PlaySessionStateNotification")
                                .and_then(Value::as_array)
                                .is_some_and(|arr| {
                                    arr.iter().any(|n| {
                                        n.get("state").and_then(Value::as_str) == Some("stopped")
                                    })
                                })
                                || container.get("state").and_then(Value::as_str)
                                    == Some("stopped");
                            debug!("plex SSE playing notification (stop={is_stop})");
                            on_activity(is_stop);
                        } else if notif_type == "timeline" {
                            on_activity(false);
                        }
                    }
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn run_sse_supervisor_step(
    client: &PlexClient,
    db: &Database,
    live: &Arc<RwLock<PlexLiveState>>,
    events: &EventBus,
    mask_usernames: bool,
    include_ips: bool,
    cancel: &CancellationToken,
    poll_fallback_secs: u64,
) -> Duration {
    run_sse_supervisor_step_with_engine(
        client,
        db,
        live,
        events,
        mask_usernames,
        include_ips,
        cancel,
        poll_fallback_secs,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_sse_supervisor_step_with_engine(
    client: &PlexClient,
    db: &Database,
    live: &Arc<RwLock<PlexLiveState>>,
    events: &EventBus,
    mask_usernames: bool,
    include_ips: bool,
    cancel: &CancellationToken,
    poll_fallback_secs: u64,
    engine: Option<&crate::PlexEngine>,
) -> Duration {
    let prior_failures = {
        let g = live.read().unwrap_or_else(|e| e.into_inner());
        match &g.health {
            PlexHealth::Degraded {
                consecutive_failures,
                ..
            } => *consecutive_failures,
            _ => 0,
        }
    };
    match client.identity().await {
        Ok(id) => {
            let mut g = live.write().unwrap_or_else(|e| e.into_inner());
            g.completed_polls = None;
            g.health = PlexHealth::Connected {
                machine_id: id.machine_identifier,
                version: id.version,
                friendly_name: id.friendly_name,
                latency_ms: id.latency_ms,
            };
        }
        Err(e) => {
            let wait = mark_client_error_with_base(live, &e, prior_failures);
            warn!(
                error = %redact_session_error(&e.to_string()),
                retry_secs = wait,
                "plex identity check failed (circuit breaker)"
            );
            return Duration::from_secs(wait.max(5));
        }
    }

    if let Err(e) =
        refresh_sessions_once(client, db, live, events, mask_usernames, include_ips).await
    {
        let wait = mark_client_error_with_base(live, &e, prior_failures);
        return Duration::from_secs(wait.max(5));
    }

    let (tx, mut rx) = tokio::sync::mpsc::channel::<bool>(16);
    let stop_from_sse = Arc::new(AtomicBool::new(false));
    let stop_from_sse_tx = Arc::clone(&stop_from_sse);
    let sse_client = client.clone();
    let sse_cancel = cancel.child_token();
    let sse_cancel_clone = sse_cancel.clone();
    let sse_started = tokio::time::Instant::now();
    let sse_handle = tokio::spawn(async move {
        pump_plex_sse(&sse_client, &sse_cancel_clone, |is_stop| {
            if is_stop {
                stop_from_sse_tx.store(true, AtomicOrdering::Release);
            }
            let _ = tx.try_send(is_stop);
        })
        .await
    });

    // Coalesced asynchronous stop-triggered sync worker so slow syncs never stall
    // session hydration or drop SSE stop events.
    let sync_pending = Arc::new(AtomicBool::new(false));
    let sync_notify = Arc::new(tokio::sync::Notify::new());
    let sync_cancel = cancel.child_token();
    let sync_worker = {
        let sync_pending = Arc::clone(&sync_pending);
        let sync_notify = Arc::clone(&sync_notify);
        let sync_cancel = sync_cancel.clone();
        let eng_opt = engine.cloned();
        let sync_client = client.clone();
        let sync_db = db.clone();
        let sync_events = events.clone();
        tokio::spawn(async move {
            loop {
                let notified = sync_notify.notified();
                if !sync_pending.swap(false, AtomicOrdering::AcqRel) {
                    tokio::select! {
                        _ = sync_cancel.cancelled() => break,
                        _ = notified => {
                            if !sync_pending.swap(false, AtomicOrdering::AcqRel) {
                                continue;
                            }
                        }
                    }
                }
                if sync_cancel.is_cancelled() {
                    break;
                }
                if let Some(ref eng) = eng_opt {
                    tokio::select! {
                        _ = sync_cancel.cancelled() => break,
                        sync_res = eng.sync_now() => {
                            if let Err(e) = sync_res {
                                debug!(
                                    error = %redact_session_error(&e.to_string()),
                                    "plex stop-triggered sync failed"
                                );
                            }
                        }
                    }
                } else {
                    tokio::select! {
                        _ = sync_cancel.cancelled() => break,
                        sync_res = crate::history::sync_watch_history(
                            &sync_client,
                            &sync_db,
                            &sync_events,
                            mask_usernames,
                        ) => {
                            if let Err(e) = sync_res {
                                debug!(
                                    error = %redact_session_error(&e.to_string()),
                                    "plex stop-triggered watch history sync failed"
                                );
                            }
                        }
                    }
                }
            }
        })
    };

    let shutdown_workers = |sse_cancel: CancellationToken,
                            sync_cancel: CancellationToken,
                            sse_handle: tokio::task::JoinHandle<Result<()>>,
                            sync_worker: tokio::task::JoinHandle<()>| async move {
        sse_cancel.cancel();
        sync_cancel.cancel();
        let sse_res = sse_handle.await;
        let _ = sync_worker.await;
        sse_res
    };

    let mut fallback_tick = tokio::time::interval(Duration::from_secs(poll_fallback_secs.max(10)));
    fallback_tick.tick().await;
    let mut last_hydrate = tokio::time::Instant::now();

    loop {
        tokio::select! {
            _ = cancel.cancelled() => {
                let _ = shutdown_workers(sse_cancel, sync_cancel, sse_handle, sync_worker).await;
                return Duration::from_secs(0);
            }
            maybe_stop = rx.recv() => {
                let Some(is_stop) = maybe_stop else {
                    if stop_from_sse.swap(false, AtomicOrdering::AcqRel) {
                        sync_pending.store(true, AtomicOrdering::Release);
                        sync_notify.notify_one();
                    }
                    let sse_res = shutdown_workers(sse_cancel, sync_cancel, sse_handle, sync_worker).await;
                    let base_failures = if sse_started.elapsed() >= Duration::from_secs(30) {
                        0
                    } else {
                        prior_failures
                    };
                    if let Ok(Err(e)) = sse_res {
                        let wait = mark_client_error_with_base(live, &e, base_failures);
                        warn!(
                            error = %redact_session_error(&e.to_string()),
                            retry_secs = wait,
                            "plex SSE stream failed (circuit breaker)"
                        );
                        return Duration::from_secs(wait.max(5));
                    }
                    let wait = backoff_secs_for_failures(base_failures.saturating_add(1)).max(5);
                    return Duration::from_secs(wait);
                };
                let effective_stop = is_stop || stop_from_sse.swap(false, AtomicOrdering::AcqRel);
                if effective_stop || last_hydrate.elapsed() >= Duration::from_secs(2) {
                    last_hydrate = tokio::time::Instant::now();
                    if let Err(e) = refresh_sessions_once(client, db, live, events, mask_usernames, include_ips).await {
                        let wait = mark_client_error_with_base(live, &e, prior_failures);
                        let _ = shutdown_workers(sse_cancel, sync_cancel, sse_handle, sync_worker).await;
                        return Duration::from_secs(wait.max(5));
                    }
                    if effective_stop {
                        sync_pending.store(true, AtomicOrdering::Release);
                        sync_notify.notify_one();
                    }
                }
            }
            _ = fallback_tick.tick() => {
                if stop_from_sse.swap(false, AtomicOrdering::AcqRel) {
                    sync_pending.store(true, AtomicOrdering::Release);
                    sync_notify.notify_one();
                }
                if let Err(e) = refresh_sessions_once(client, db, live, events, mask_usernames, include_ips).await {
                    let wait = mark_client_error_with_base(live, &e, prior_failures);
                    let _ = shutdown_workers(sse_cancel, sync_cancel, sse_handle, sync_worker).await;
                    return Duration::from_secs(wait.max(5));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, http::Uri, response::Response, Router};
    use monarr_core::SecretString;
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn pump_plex_sse_parses_json_events_and_errors_on_oversized_frame() {
        let app = Router::new().fallback(|uri: Uri| async move {
            if uri.path().starts_with("/big/") {
                let huge = vec![b'a'; 270 * 1024];
                Response::builder()
                    .header("content-type", "text/event-stream")
                    .body(Body::from(huge))
                    .unwrap()
            } else {
                let body = concat!(
                    "data: {\"NotificationContainer\":{\"type\":\"playing\",\"PlaySessionStateNotification\":[{\"state\":\"playing\"}]}}\n\n",
                    "data: {\"NotificationContainer\":{\"type\":\"playing\",\"PlaySessionStateNotification\":[{\"state\":\"stopped\"}]}}\n\n",
                    "data: {\"NotificationContainer\":{\"type\":\"timeline\"}}\n\n",
                    "data: {\"NotificationContainer\":{\"type\":\"noise\",\"note\":\"\\\"playing\\\"\"}}\n\n"
                );
                Response::builder()
                    .header("content-type", "text/event-stream")
                    .body(Body::from(body))
                    .unwrap()
            }
        });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let c_ok = PlexClient::new(
            &format!("http://{addr}/ok"),
            SecretString::new("tok"),
            "cid".into(),
        )
        .unwrap();
        let cancel = CancellationToken::new();
        let mut events = Vec::new();
        pump_plex_sse(&c_ok, &cancel, |is_stop| events.push(is_stop))
            .await
            .unwrap();
        assert_eq!(events, vec![false, true, false]);

        let c_big = PlexClient::new(
            &format!("http://{addr}/big"),
            SecretString::new("tok"),
            "cid".into(),
        )
        .unwrap();
        let err = pump_plex_sse(&c_big, &cancel, |_| {}).await.unwrap_err();
        assert!(err.to_string().contains("256 KiB"));
    }

    #[test]
    fn mark_client_error_clears_active_sessions_on_degraded_outage() {
        let live = Arc::new(RwLock::new(PlexLiveState {
            health: PlexHealth::Connected {
                machine_id: "m1".into(),
                version: None,
                friendly_name: None,
                latency_ms: 5,
            },
            active_sessions: vec![PlexSessionSummary {
                session_key: "s1".into(),
                rating_key: "r1".into(),
                parent_rating_key: None,
                title: "Movie".into(),
                parent_title: None,
                grandparent_title: None,
                item_type: "movie".into(),
                user: "alice".into(),
                player: "Web".into(),
                platform: None,
                state: "playing".into(),
                decision: "direct play".into(),
                is_transcode: false,
                transcode_detail: None,
                bitrate_kbps: None,
                view_offset_ms: 1000,
                duration_ms: 10000,
                progress_pct: 10.0,
                thumb_path: None,
                catalog_item_id: None,
                player_ip: None,
            }],
            last_sync: None,
            last_sessions_at: Some(Utc::now()),
            completed_polls: None,
        }));
        let wait = mark_client_error(&live, &MonarrError::Network("timeout".into()));
        assert_eq!(wait, 5);
        let g = live.read().unwrap();
        assert!(matches!(g.health, PlexHealth::Degraded { .. }));
        assert!(
            g.active_sessions.is_empty(),
            "stale active_sessions must be cleared on Degraded network outage"
        );
    }

    #[test]
    fn byte_cap_policy_maps_to_degraded_not_auth_failed() {
        let live = Arc::new(RwLock::new(PlexLiveState::default()));
        let wait = mark_client_error(
            &live,
            &MonarrError::Policy("response payload exceeded 4194304 byte cap".into()),
        );
        assert_eq!(wait, 5);
        assert!(matches!(
            live.read().unwrap().health,
            PlexHealth::Degraded { .. }
        ));

        let auth_wait = mark_client_error(
            &live,
            &MonarrError::Policy("plex authentication rejected (HTTP 401)".into()),
        );
        assert_eq!(auth_wait, 300);
        assert!(matches!(
            live.read().unwrap().health,
            PlexHealth::AuthFailed { .. }
        ));
    }

    #[tokio::test]
    async fn sse_502_backs_off_exponentially_without_resetting_on_identity_ok() {
        use axum::{http::StatusCode, routing::get, Json, Router};
        use serde_json::json;

        let app = Router::new()
            .without_v07_checks()
            .route(
                "/identity",
                get(|| async {
                    Json(json!({
                        "MediaContainer": {
                            "machineIdentifier": "m-backoff",
                            "version": "1.41.0"
                        }
                    }))
                }),
            )
            .route(
                "/status/sessions",
                get(|| async { Json(json!({ "MediaContainer": { "Metadata": [] } })) }),
            )
            .route(
                "/:/eventsource/notifications",
                get(|| async { StatusCode::BAD_GATEWAY }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = PlexClient::new(
            &format!("http://{addr}"),
            SecretString::new("tok"),
            "cid".into(),
        )
        .unwrap();
        let db = Database::open_in_memory().unwrap();
        let live = Arc::new(RwLock::new(PlexLiveState::default()));
        let events = EventBus::new(16);
        let cancel = CancellationToken::new();

        let w1 =
            run_sse_supervisor_step(&client, &db, &live, &events, false, false, &cancel, 60).await;
        let w2 =
            run_sse_supervisor_step(&client, &db, &live, &events, false, false, &cancel, 60).await;
        let w3 =
            run_sse_supervisor_step(&client, &db, &live, &events, false, false, &cancel, 60).await;
        assert_eq!(w1, Duration::from_secs(5));
        assert_eq!(w2, Duration::from_secs(15));
        assert_eq!(w3, Duration::from_secs(60));
    }

    #[tokio::test]
    async fn slow_sync_does_not_stall_sse_session_refresh() {
        use axum::{routing::get, Json, Router};
        use serde_json::json;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let sessions_hits = Arc::new(AtomicUsize::new(0));
        let sessions_hits_srv = Arc::clone(&sessions_hits);
        let (sse_tx, sse_rx) = tokio::sync::mpsc::channel::<
            std::result::Result<axum::body::Bytes, std::io::Error>,
        >(16);
        let sse_rx = Arc::new(tokio::sync::Mutex::new(Some(sse_rx)));

        let app = Router::new()
            .without_v07_checks()
            .route(
                "/identity",
                get(|| async {
                    Json(json!({ "MediaContainer": { "machineIdentifier": "m-slow" } }))
                }),
            )
            .route(
                "/status/sessions",
                get(move || {
                    let h = Arc::clone(&sessions_hits_srv);
                    async move {
                        h.fetch_add(1, Ordering::SeqCst);
                        Json(json!({ "MediaContainer": { "Metadata": [] } }))
                    }
                }),
            )
            .route(
                "/status/sessions/history/all",
                get(|| async {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    Json(json!({ "MediaContainer": { "Metadata": [] } }))
                }),
            )
            .route(
                "/:/eventsource/notifications",
                get({
                    let sse_rx = Arc::clone(&sse_rx);
                    move || {
                        let sse_rx = Arc::clone(&sse_rx);
                        async move {
                            let rx = sse_rx.lock().await.take().unwrap();
                            let stream = futures::stream::unfold(rx, |mut rx| async move {
                                rx.recv().await.map(|item| (item, rx))
                            });
                            Response::builder()
                                .header("content-type", "text/event-stream")
                                .body(Body::from_stream(stream))
                                .unwrap()
                        }
                    }
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = PlexClient::new(
            &format!("http://{addr}"),
            SecretString::new("tok"),
            "cid".into(),
        )
        .unwrap();
        let db = Database::open_in_memory().unwrap();
        let live = Arc::new(RwLock::new(PlexLiveState::default()));
        let events = EventBus::new(16);
        let cancel = CancellationToken::new();
        let handle = tokio::spawn({
            let c = cancel.clone();
            let s = Arc::clone(&sessions_hits);
            let _ = s;
            async move {
                run_sse_supervisor_step(&client, &db, &live, &events, false, false, &c, 60).await
            }
        });

        for _ in 0..50 {
            if sessions_hits.load(Ordering::SeqCst) >= 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // Trigger a stop (starts 2s history fetch), then send another stop 50ms later;
        // session refresh must run immediately without waiting 2s.
        let stop_frame = axum::body::Bytes::from_static(
            b"data: {\"NotificationContainer\":{\"type\":\"playing\",\"PlaySessionStateNotification\":[{\"state\":\"stopped\"}]}}\n\n",
        );
        sse_tx.send(Ok(stop_frame.clone())).await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        let before = sessions_hits.load(Ordering::SeqCst);
        sse_tx.send(Ok(stop_frame)).await.unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_millis(600);
        while sessions_hits.load(Ordering::SeqCst) <= before
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert!(
            sessions_hits.load(Ordering::SeqCst) > before,
            "session refresh stalled behind slow stop-triggered sync"
        );
        cancel.cancel();
        let _ = handle.await.unwrap();
    }
}
