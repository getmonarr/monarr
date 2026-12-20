//! Live event WebSocket (`/ws/events`), connection permit guards, and keepalive loop.

use crate::auth;
use crate::middleware::{check_auth, check_ws_query_token, json_err, EffectiveWebConfig};
use crate::telemetry::WebTelemetryState;
use crate::WebAppState;
use axum::body::Bytes;
use axum::extract::ws::Message;
use axum::extract::ws::WebSocket;
use axum::extract::ws::WebSocketUpgrade;
use axum::extract::Extension;
use axum::extract::Query;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::response::Response;
use monarr_core::EventBus;
use monarr_core::MonarrEvent;
use serde::Deserialize;
use serde_json::json;
use serde_json::Value;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

pub(crate) const MAX_CONCURRENT_WS_CONNECTIONS: usize = 32;

pub(crate) const WS_PING_INTERVAL: Duration = Duration::from_secs(30);

pub(crate) const WS_IDLE_TIMEOUT: Duration = Duration::from_secs(90);

#[derive(Clone, Copy)]
pub(crate) enum WsKind {
    Events,
    Globe,
}

pub(crate) struct WsActiveGuard {
    tel: Arc<WebTelemetryState>,
    kind: WsKind,
    _permit: tokio::sync::OwnedSemaphorePermit,
}

impl WsActiveGuard {
    pub(crate) fn new(
        tel: Arc<WebTelemetryState>,
        kind: WsKind,
        permit: tokio::sync::OwnedSemaphorePermit,
    ) -> Self {
        tel.ws_total_connected.fetch_add(1, Ordering::Relaxed);
        match kind {
            WsKind::Events => {
                tel.ws_events_active.fetch_add(1, Ordering::Relaxed);
            }
            WsKind::Globe => {
                tel.ws_globe_active.fetch_add(1, Ordering::Relaxed);
            }
        }
        Self {
            tel,
            kind,
            _permit: permit,
        }
    }
}

pub(crate) async fn send_ws_with_timeout(socket: &mut WebSocket, msg: Message) -> bool {
    matches!(
        tokio::time::timeout(Duration::from_secs(5), socket.send(msg)).await,
        Ok(Ok(()))
    )
}

impl Drop for WsActiveGuard {
    fn drop(&mut self) {
        match self.kind {
            WsKind::Events => {
                self.tel.ws_events_active.fetch_sub(1, Ordering::Relaxed);
            }
            WsKind::Globe => {
                self.tel.ws_globe_active.fetch_sub(1, Ordering::Relaxed);
            }
        }
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct WsAuthParams {
    token: Option<String>,
    ticket: Option<String>,
}

pub(crate) fn serialize_ws_event(ev: &MonarrEvent) -> Option<String> {
    // Publish rates and removals immediately, even while qBit is slow.
    // Use the same identity as the list without a per-subscriber proof lookup.
    if let MonarrEvent::TransferDelta { updated, .. } = ev {
        let mut wire = None;
        for (index, row) in updated.iter().enumerate() {
            if let Some(key) = crate::cache::badge_key(row) {
                if wire.is_none() {
                    wire = Some(serde_json::to_value(ev).ok()?);
                }
                wire.as_mut()?["updated"][index]["badge_key"] = Value::String(key);
            }
        }
        if let Some(value) = wire {
            return serde_json::to_string(&value).ok();
        }
    }
    serde_json::to_string(ev).ok()
}

pub(crate) async fn ws_events(
    ws: std::result::Result<
        WebSocketUpgrade,
        axum::extract::ws::rejection::WebSocketUpgradeRejection,
    >,
    State(st): State<WebAppState>,
    Extension(tel): Extension<Arc<WebTelemetryState>>,
    Extension(ws_tickets): Extension<Arc<auth::WsTicketStore>>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    headers: HeaderMap,
    Query(params): Query<WsAuthParams>,
) -> Response {
    let eff_cfg = eff_cfg_ext
        .as_ref()
        .map(|Extension(c)| c.0.as_ref())
        .unwrap_or(&st.cfg);
    let mut authorized = check_auth(eff_cfg, &headers)
        || check_ws_query_token(eff_cfg, params.token.as_deref())
        || params
            .ticket
            .as_deref()
            .is_some_and(|t| ws_tickets.consume(t, auth::WsTicketScope::Events));
    if !authorized {
        let cookie_tok = auth::extract_session_cookie(&headers);
        if let Some(tok) = cookie_tok.as_deref().or(params.token.as_deref()) {
            if let Ok(val) = st.control.seerr_validate_session(tok).await {
                if val.get("valid").and_then(Value::as_bool).unwrap_or(false)
                    && val
                        .get("user")
                        .and_then(|u| u.get("role"))
                        .and_then(Value::as_str)
                        .is_some_and(|r| r.eq_ignore_ascii_case("admin"))
                {
                    authorized = true;
                }
            }
        }
    }
    if !authorized {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let ws = match ws {
        Ok(ws) => ws,
        Err(rejection) => {
            tel.record_ws_error();
            return rejection.into_response();
        }
    };
    let Some(permit) = tel.try_acquire_ws_permit() else {
        tel.record_ws_error();
        return json_err(
            StatusCode::SERVICE_UNAVAILABLE,
            "too many active websocket connections",
        );
    };
    ws.max_message_size(64 * 1024)
        .on_upgrade(move |socket| handle_ws(socket, st, tel, permit))
}

async fn handle_ws(
    socket: WebSocket,
    st: WebAppState,
    tel: Arc<WebTelemetryState>,
    permit: tokio::sync::OwnedSemaphorePermit,
) {
    handle_ws_with_keepalive(
        socket,
        st.events,
        tel,
        permit,
        WS_PING_INTERVAL,
        WS_IDLE_TIMEOUT,
    )
    .await;
}

pub(crate) async fn handle_ws_with_keepalive(
    mut socket: WebSocket,
    events: EventBus,
    tel: Arc<WebTelemetryState>,
    permit: tokio::sync::OwnedSemaphorePermit,
    ping_every: Duration,
    idle_timeout: Duration,
) {
    let _ws_guard = WsActiveGuard::new(Arc::clone(&tel), WsKind::Events, permit);
    let mut rx = events.subscribe();
    let mut last_activity = tokio::time::Instant::now();
    let mut ping_interval =
        tokio::time::interval_at(tokio::time::Instant::now() + ping_every, ping_every);
    ping_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = ping_interval.tick() => {
                if last_activity.elapsed() >= idle_timeout {
                    break;
                }
                if !send_ws_with_timeout(&mut socket, Message::Ping(Bytes::new())).await {
                    break;
                }
            }
            ev_res = rx.recv() => match ev_res {
                Ok(ev) => {
                    if let Some(txt) = serialize_ws_event(&ev) {
                        if !send_ws_with_timeout(&mut socket, Message::Text(txt.into())).await {
                            break;
                        }
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                    tel.record_ws_error();
                    let notice = json!({
                        "type": "stream_lagged",
                        "skipped": skipped,
                        "at": chrono::Utc::now(),
                    });
                    if !send_ws_with_timeout(&mut socket, Message::Text(notice.to_string().into()))
                        .await
                    {
                        break;
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            },
            incoming = socket.recv() => match incoming {
                Some(Ok(Message::Close(_))) => {
                    // Advance socket once so tokio-tungstenite flushes its queued Close reply frame.
                    let _ = tokio::time::timeout(Duration::from_millis(200), socket.recv()).await;
                    break;
                }
                None | Some(Err(_)) => break,
                Some(Ok(Message::Ping(payload))) => {
                    last_activity = tokio::time::Instant::now();
                    if !send_ws_with_timeout(&mut socket, Message::Pong(payload)).await {
                        break;
                    }
                }
                Some(Ok(Message::Pong(_))) | Some(Ok(Message::Text(_))) | Some(Ok(Message::Binary(_))) => {
                    last_activity = tokio::time::Instant::now();
                }
            }
        }
    }
}
