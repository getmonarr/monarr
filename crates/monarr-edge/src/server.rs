use crate::acme::{start_acme_tls, validate_acme_config, AcmeChallengeStore};
use crate::capmail_auth::{validate_capmail_auth_config, CapmailEdgeAuthenticator};
use crate::error::{EdgeError, Result};
use crate::filter::EdgeFilter;
use crate::health::{spawn_health_probers, HealthRegistry};
use crate::proxy::{build_upstream_client, EdgeProxy};
use crate::tls::{build_tls_acceptor, spawn_http_redirect_server, validate_tls_files};
use http::Request;
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use monarr_core::EdgeConfig;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing::{info, warn};

const MAX_CONCURRENT_CONNECTIONS: usize = 4096;

/// Handle returned by [`start_edge_server`] for tests and embedded runners.
pub struct EdgeRunningHandle {
    pub listen_addr: SocketAddr,
    pub redirect_addr: Option<SocketAddr>,
    pub tls_enabled: bool,
    pub acme_challenges: Option<Arc<AcmeChallengeStore>>,
    pub health: Arc<HealthRegistry>,
    pub task: tokio::task::JoinHandle<()>,
}

/// Validate `[edge]` configuration, TLS PEM/ACME settings, and CAPMail pubkeys/revocation file
/// without binding sockets or opening SQLite.
pub fn check_edge_config(cfg: &EdgeConfig) -> Result<()> {
    cfg.validate()?;
    validate_tls_files(&cfg.tls)?;
    validate_acme_config(&cfg.tls.acme)?;
    validate_capmail_auth_config(&cfg.capmail_auth)?;
    Ok(())
}

/// Start the `monarr-edge` server and its background health/TLS/revocation tasks.
pub async fn start_edge_server(
    cfg: EdgeConfig,
    cancel: CancellationToken,
) -> Result<EdgeRunningHandle> {
    start_edge_server_with_filters(cfg, Vec::new(), cancel).await
}

/// Start the `monarr-edge` server with custom Pingora-style [`EdgeFilter`] hooks registered.
pub async fn start_edge_server_with_filters(
    cfg: EdgeConfig,
    extra_filters: Vec<Arc<dyn EdgeFilter>>,
    cancel: CancellationToken,
) -> Result<EdgeRunningHandle> {
    cfg.validate()?;
    let bind_addr: SocketAddr = cfg
        .bind_addr
        .parse()
        .map_err(|e| EdgeError::Config(format!("invalid bind_addr '{}': {e}", cfg.bind_addr)))?;

    let acme_enabled = cfg.tls.acme.enabled;
    let tls_enabled = acme_enabled || cfg.tls.cert_path.is_some();
    let static_tls_acceptor = if !acme_enabled && cfg.tls.cert_path.is_some() {
        let (acceptor, _resolver) = build_tls_acceptor(&cfg.tls, cancel.clone())?;
        Some(acceptor)
    } else {
        None
    };

    let idle_keepalive = Duration::from_secs(cfg.timeouts.idle_keepalive_secs.max(1));
    let client = build_upstream_client(
        Duration::from_secs(cfg.timeouts.connect_timeout_secs.max(1)),
        idle_keepalive,
    );
    let health = Arc::new(HealthRegistry::new());
    spawn_health_probers(&cfg, health.clone(), client.clone(), cancel.clone());

    let auth = CapmailEdgeAuthenticator::new(&cfg.capmail_auth, cancel.clone())?;
    let mut edge_proxy = EdgeProxy::new(&cfg, health.clone(), client, auth)?;
    edge_proxy.extra_filters = extra_filters;
    let proxy = Arc::new(edge_proxy);

    let listener = TcpListener::bind(bind_addr).await?;
    let listen_addr = listener.local_addr()?;

    let acme_challenges = if acme_enabled || cfg.http_redirect_bind.is_some() {
        Some(AcmeChallengeStore::new())
    } else {
        None
    };

    let mut redir_task_handle = None;
    let redirect_addr = if let Some(ref raw_redir) = cfg.http_redirect_bind {
        let redir_addr: SocketAddr = raw_redir
            .parse()
            .map_err(|e| EdgeError::Config(format!("invalid http_redirect_bind: {e}")))?;
        let (bound, redir_task) = spawn_http_redirect_server(
            redir_addr,
            listen_addr.port(),
            cfg.allowed_hosts.clone(),
            acme_challenges.clone(),
            cancel.clone(),
        )
        .await?;
        redir_task_handle = Some(redir_task);
        Some(bound)
    } else {
        None
    };

    let tls_acceptor = if acme_enabled {
        let challenges = acme_challenges
            .clone()
            .unwrap_or_else(AcmeChallengeStore::new);
        match start_acme_tls(&cfg.tls, challenges, cancel.clone()).await {
            Ok((acceptor, _resolver)) => Some(acceptor),
            Err(err) => {
                if let Some(redir_task) = redir_task_handle {
                    redir_task.abort();
                }
                return Err(err);
            }
        }
    } else {
        static_tls_acceptor
    };

    info!(
        listen = %listen_addr,
        upstream = %cfg.upstream_url,
        tls = tls_enabled,
        acme = acme_enabled,
        redirect = ?redirect_addr,
        capmail_auth = cfg.capmail_auth.enabled,
        "monarr-edge started"
    );

    let shutdown_grace = Duration::from_secs(cfg.timeouts.shutdown_grace_secs.max(1));
    let conn_sem = Arc::new(Semaphore::new(MAX_CONCURRENT_CONNECTIONS));
    let active_tracker = TaskTracker::new();

    let task = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = cancel.cancelled() => {
                    info!("monarr-edge shutting down; draining active connections");
                    break;
                }
                accepted = listener.accept() => {
                    let (stream, peer_addr) = match accepted {
                        Ok(pair) => pair,
                        Err(e) => {
                            warn!(error = %e, "edge accept error");
                            tokio::time::sleep(Duration::from_millis(10)).await;
                            continue;
                        }
                    };
                    let Ok(permit) = conn_sem.clone().try_acquire_owned() else {
                        warn!(peer = %peer_addr, "edge max concurrent connections reached; dropping");
                        drop(stream);
                        continue;
                    };
                    let proxy_clone = proxy.clone();
                    let acceptor_clone = tls_acceptor.clone();
                    let peer_ip = peer_addr.ip();
                    let conn_cancel = cancel.clone();
                    let conn_tracker = active_tracker.clone();

                    active_tracker.spawn(async move {
                        if let Some(acceptor) = acceptor_clone {
                            let hs = tokio::select! {
                                _ = conn_cancel.cancelled() => return,
                                res = tokio::time::timeout(Duration::from_secs(10), acceptor.accept(stream)) => res,
                            };
                            match hs {
                                Ok(Ok(tls_stream)) => {
                                    serve_http(
                                        tls_stream,
                                        proxy_clone,
                                        peer_ip,
                                        true,
                                        idle_keepalive,
                                        permit,
                                        conn_tracker,
                                        conn_cancel,
                                    )
                                    .await;
                                }
                                Ok(Err(e)) => {
                                    tracing::debug!(peer = %peer_ip, error = %e, "TLS handshake failed");
                                }
                                Err(_) => {
                                    tracing::debug!(peer = %peer_ip, "TLS handshake timed out");
                                }
                            }
                        } else {
                            serve_http(
                                stream,
                                proxy_clone,
                                peer_ip,
                                false,
                                idle_keepalive,
                                permit,
                                conn_tracker,
                                conn_cancel,
                            )
                            .await;
                        }
                    });
                }
            }
        }
        active_tracker.close();
        if tokio::time::timeout(shutdown_grace, active_tracker.wait())
            .await
            .is_err()
        {
            warn!("monarr-edge shutdown grace period expired with active connections");
        }
    });

    Ok(EdgeRunningHandle {
        listen_addr,
        redirect_addr,
        tls_enabled,
        acme_challenges,
        health,
        task,
    })
}

/// Start `monarr-edge` and await graceful shutdown driven by `cancel`.
pub async fn run_edge_server(cfg: EdgeConfig, cancel: CancellationToken) -> Result<()> {
    let handle = start_edge_server(cfg, cancel).await?;
    let _ = handle.task.await;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn serve_http<I>(
    io_stream: I,
    proxy: Arc<EdgeProxy>,
    peer_ip: std::net::IpAddr,
    is_tls: bool,
    idle_timeout: Duration,
    permit: OwnedSemaphorePermit,
    tracker: TaskTracker,
    cancel: CancellationToken,
) where
    I: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let permit_slot = Arc::new(Mutex::new(Some(permit)));
    let io = TokioIo::new(io_stream);
    let svc_cancel = cancel.clone();
    let svc = service_fn(move |req: Request<Incoming>| {
        let proxy = proxy.clone();
        let permit_slot = permit_slot.clone();
        let tracker = tracker.clone();
        let cancel = svc_cancel.clone();
        async move {
            Ok::<_, Infallible>(
                proxy
                    .handle_with_conn(
                        req,
                        peer_ip,
                        is_tls,
                        Some(permit_slot),
                        Some(tracker),
                        cancel,
                    )
                    .await,
            )
        }
    });
    let mut builder = hyper_util::server::conn::auto::Builder::new(TokioExecutor::new());
    builder
        .http1()
        .keep_alive(true)
        .timer(TokioTimer::new())
        .header_read_timeout(idle_timeout);
    builder
        .http2()
        .timer(TokioTimer::new())
        .keep_alive_interval(Some(Duration::from_secs(20)))
        .keep_alive_timeout(Duration::from_secs(10));
    let conn = builder.serve_connection_with_upgrades(io, svc);
    tokio::pin!(conn);
    tokio::select! {
        _ = &mut conn => {}
        _ = cancel.cancelled() => {
            conn.as_mut().graceful_shutdown();
            let _ = conn.await;
        }
    }
}
