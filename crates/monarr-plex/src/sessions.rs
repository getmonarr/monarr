use crate::client::{PlexClient, PlexSessionSummary};
use crate::sync::PlexSyncReport;
use chrono::{DateTime, Utc};
use futures::StreamExt;
use monarr_core::{EventBus, MonarrError, MonarrEvent, Result};
use monarr_db::Database;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

/// Maximum age of `PlexLiveState::last_sessions_at` before active streams are treated as stale
/// and no longer defer background maintenance.
pub const PLEX_SESSIONS_STALE_SECS: i64 = 300;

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
}

impl Default for PlexLiveState {
    fn default() -> Self {
        Self {
            health: PlexHealth::Unconfigured,
            active_sessions: Vec::new(),
            last_sync: None,
            last_sessions_at: None,
        }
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
    let mut sessions = client.sessions(mask_usernames, include_ips).await?;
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
        g.active_sessions = sessions.clone();
        g.last_sessions_at = Some(Utc::now());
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

pub fn mark_client_error(live: &Arc<RwLock<PlexLiveState>>, err: &MonarrError) -> u64 {
    let mut g = live.write().unwrap_or_else(|e| e.into_inner());
    match err {
        MonarrError::Policy(msg) => {
            g.health = PlexHealth::AuthFailed {
                last_error: msg.clone(),
            };
            g.active_sessions.clear();
            300
        }
        _ => {
            let prev_fail = match &g.health {
                PlexHealth::Degraded {
                    consecutive_failures,
                    ..
                } => *consecutive_failures,
                _ => 0,
            };
            let next_fail = prev_fail.saturating_add(1);
            let wait_secs = backoff_secs_for_failures(next_fail);
            let next_at = Utc::now() + chrono::Duration::seconds(wait_secs as i64);
            g.health = PlexHealth::Degraded {
                consecutive_failures: next_fail,
                last_error: err.to_string(),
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
                let chunk = chunk_res.map_err(|e| MonarrError::Network(format!("plex SSE read error: {e}")))?;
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
    match client.identity().await {
        Ok(id) => {
            let mut g = live.write().unwrap_or_else(|e| e.into_inner());
            g.health = PlexHealth::Connected {
                machine_id: id.machine_identifier,
                version: id.version,
                friendly_name: id.friendly_name,
                latency_ms: id.latency_ms,
            };
        }
        Err(e) => {
            let wait = mark_client_error(live, &e);
            warn!(error = %e, retry_secs = wait, "plex identity check failed (circuit breaker)");
            return Duration::from_secs(wait.max(5));
        }
    }

    if let Err(e) =
        refresh_sessions_once(client, db, live, events, mask_usernames, include_ips).await
    {
        let wait = mark_client_error(live, &e);
        return Duration::from_secs(wait.max(5));
    }

    let (tx, mut rx) = tokio::sync::mpsc::channel::<bool>(16);
    let sse_client = client.clone();
    let sse_cancel = cancel.child_token();
    let sse_cancel_clone = sse_cancel.clone();
    let sse_handle = tokio::spawn(async move {
        let _ = pump_plex_sse(&sse_client, &sse_cancel_clone, |is_stop| {
            let _ = tx.try_send(is_stop);
        })
        .await;
    });

    let mut fallback_tick = tokio::time::interval(Duration::from_secs(poll_fallback_secs.max(10)));
    fallback_tick.tick().await;
    let mut last_hydrate = tokio::time::Instant::now();

    loop {
        tokio::select! {
            _ = cancel.cancelled() => {
                sse_cancel.cancel();
                let _ = sse_handle.await;
                return Duration::from_secs(0);
            }
            maybe_stop = rx.recv() => {
                let Some(is_stop) = maybe_stop else {
                    // SSE stream disconnected; return short backoff to reconnect.
                    sse_cancel.cancel();
                    let _ = sse_handle.await;
                    return Duration::from_secs(5);
                };
                if is_stop || last_hydrate.elapsed() >= Duration::from_secs(2) {
                    last_hydrate = tokio::time::Instant::now();
                    if let Err(e) = refresh_sessions_once(client, db, live, events, mask_usernames, include_ips).await {
                        let wait = mark_client_error(live, &e);
                        sse_cancel.cancel();
                        let _ = sse_handle.await;
                        return Duration::from_secs(wait.max(5));
                    }
                    if is_stop {
                        if let Some(eng) = engine {
                            tokio::select! {
                                _ = cancel.cancelled() => {
                                    sse_cancel.cancel();
                                    let _ = sse_handle.await;
                                    return Duration::from_secs(0);
                                }
                                sync_res = eng.sync_now() => {
                                    if let Err(e) = sync_res {
                                        debug!(
                                            error = %monarr_core::redact_audit_detail(&e.to_string()),
                                            "plex stop-triggered sync failed"
                                        );
                                    }
                                }
                            }
                        } else if let Err(e) =
                            crate::history::sync_watch_history(client, db, events, mask_usernames)
                                .await
                        {
                            debug!(
                                error = %monarr_core::redact_audit_detail(&e.to_string()),
                                "plex stop-triggered watch history sync failed"
                            );
                        }
                    }
                }
            }
                _ = fallback_tick.tick() => {
                if let Err(e) = refresh_sessions_once(client, db, live, events, mask_usernames, include_ips).await {
                    let wait = mark_client_error(live, &e);
                    sse_cancel.cancel();
                    let _ = sse_handle.await;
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
}
