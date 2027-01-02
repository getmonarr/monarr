//! Local CLI queries and a same-user stdio relay while the daemon owns SQLite's exclusive lock.
use super::*;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[derive(Clone, Copy)]
#[repr(u8)]
pub enum Query {
    Status = 1,
    Modules,
    Transfers,
    GuardianAudit,
    #[cfg(feature = "mcp")]
    Stdio,
}

const OP_JSON_RPC: u8 = 0x7F;
const MAX_RPC_REQ_BYTES: usize = 512 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum LocalRequest {
    #[cfg(unix)]
    Ecosystem(crate::ecosystem::Action),
    #[cfg(all(unix, feature = "swarm"))]
    EmbeddedMycelium(crate::swarm_cli::EmbeddedRequest),
    Check,
    DbCheck {
        full: bool,
        telemetry: bool,
    },
    DbCheckpoint {
        telemetry: bool,
    },
    DbBackup {
        output: PathBuf,
        telemetry: bool,
    },
    SecretsList,
    SecretsSet {
        key: String,
        payload: Value,
    },
    SecretsDelete {
        key: String,
    },
    Drain {
        stop_intake: bool,
    },
}

#[cfg_attr(not(feature = "media-library"), allow(unused_variables, unused_mut))]
pub(crate) async fn enrich_status_json_with_probe(rt: &MonarrRuntime, mut status: Value) -> Value {
    #[cfg(feature = "media-library")]
    if let Some(obj) = status.as_object_mut() {
        obj.entry("media_probe")
            .or_insert_with(|| rt.media.probe_capability_status());
    }
    status
}

pub(crate) fn compute_hardlink_preflight(
    dl_roots: &[PathBuf],
    media_roots: &[PathBuf],
) -> Vec<Value> {
    let mut preflight = Vec::new();
    if !dl_roots.is_empty() && !media_roots.is_empty() {
        for dl in dl_roots {
            for media in media_roots {
                let (same, warning) = match monarr_storage::StorageEngine::same_filesystem(dl, media)
                {
                    Ok(true) => (true, None),
                    Ok(false) => (
                        false,
                        Some(
                            "download_root and media_root are on different filesystems; hardlinks will fall back to reflinks or copies"
                                .to_string(),
                        ),
                    ),
                    Err(e) => (false, Some(format!("stat failed: {e}"))),
                };
                preflight.push(json!({
                    "download_root": dl,
                    "media_root": media,
                    "same_filesystem": same,
                    "warning": warning,
                }));
            }
        }
    }
    preflight
}

async fn evaluate_drain_status(rt: &MonarrRuntime, stop_intake: bool) -> Result<Value> {
    #[cfg(any(
        feature = "mediaserver",
        feature = "media-subtitles",
        feature = "media-feeds",
        feature = "collections",
        feature = "transcode",
        feature = "integrity"
    ))]
    let intake_stopped = {
        if stop_intake {
            rt.postprocess_worker.stop_intake();
        }
        rt.postprocess_worker.is_intake_stopped()
    };
    #[cfg(not(any(
        feature = "mediaserver",
        feature = "media-subtitles",
        feature = "media-feeds",
        feature = "collections",
        feature = "transcode",
        feature = "integrity"
    )))]
    let intake_stopped = {
        let _ = stop_intake;
        false
    };

    let running_postprocess_jobs: i64 = rt
        .db
        .with_conn(|conn| {
            conn.query_row(
                "SELECT COUNT(*) FROM postprocess_jobs WHERE status = 'running'",
                [],
                |r| r.get(0),
            )
            .map_err(|e| monarr_core::MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap_or(0);

    let adm = rt.admission.snapshot();
    let heavy_active = adm.heavy_capacity.saturating_sub(adm.heavy_available);
    let medium_active = adm.medium_capacity.saturating_sub(adm.medium_available);
    let byte_verify_active = adm
        .byte_verify_capacity
        .saturating_sub(adm.byte_verify_available);
    let byte_verify_readers = monarr_core::active_byte_verify_readers_count();

    let idle = running_postprocess_jobs == 0
        && heavy_active == 0
        && medium_active == 0
        && byte_verify_active == 0
        && byte_verify_readers == 0
        && adm.heavy_waiting == 0
        && adm.medium_waiting == 0
        && adm.byte_verify_waiting == 0;

    Ok(json!({
        "daemon_running": true,
        "intake_stopped": intake_stopped,
        "idle": idle,
        "ready_for_cutover": idle,
        "running_postprocess_jobs": running_postprocess_jobs,
        "active_work": {
            "heavy_active": heavy_active,
            "heavy_waiting": adm.heavy_waiting,
            "medium_active": medium_active,
            "medium_waiting": adm.medium_waiting,
            "byte_verify_active": byte_verify_active,
            "byte_verify_readers": byte_verify_readers,
            "byte_verify_waiting": adm.byte_verify_waiting,
        }
    }))
}

#[cfg(unix)]
mod unix {
    use super::*;
    use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{UnixListener, UnixStream};

    // The Unix socket address is limited to 104 bytes on macOS. Derive
    // the same short fallback for CLI and daemon even with different TMPDIRs.
    fn path(cfg: &MonarrConfig, create: bool) -> std::io::Result<PathBuf> {
        use std::os::unix::fs::DirBuilderExt;
        let db = cfg.resolved_db_path();
        let mut adjacent = db
            .canonicalize()
            .unwrap_or_else(|_| db.clone())
            .into_os_string();
        adjacent.push(".cli.sock");
        if adjacent.len() < 104 {
            return Ok(adjacent.into());
        }
        let meta = std::fs::metadata(&db)?;
        let uid = local_uid()?;
        let dir = PathBuf::from(format!("/tmp/monarr-cli-{uid}"));
        if create {
            match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e),
            }
        }
        let parent = std::fs::symlink_metadata(&dir)?;
        if !parent.is_dir() || parent.uid() != uid || parent.mode() & 0o077 != 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "unsafe CLI socket directory",
            ));
        }
        Ok(dir.join(format!("{:x}-{:x}.sock", meta.dev(), meta.ino())))
    }

    fn local_uid() -> std::io::Result<u32> {
        Ok(UnixStream::pair()?.0.peer_cred()?.uid())
    }

    async fn connect(cfg: &MonarrConfig) -> Result<Option<UnixStream>> {
        let path = match path(cfg, false) {
            Ok(path) => path,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        match UnixStream::connect(path).await {
            Ok(socket) if socket.peer_cred()?.uid() == local_uid()? => Ok(Some(socket)),
            Ok(_) => anyhow::bail!("CLI socket owner differs from current user"),
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::NotFound
                        | std::io::ErrorKind::ConnectionRefused
                        | std::io::ErrorKind::InvalidInput
                ) =>
            {
                Ok(None)
            }
            Err(e) => Err(e.into()),
        }
    }

    #[cfg(feature = "swarm")]
    pub async fn is_running(cfg: &MonarrConfig) -> Result<bool> {
        Ok(connect(cfg).await?.is_some())
    }

    #[cfg(feature = "mcp")]
    pub async fn forward_stdio(cfg: &MonarrConfig) -> Result<bool> {
        let Some(mut socket) = connect(cfg).await? else {
            return Ok(false);
        };
        socket.write_u8(Query::Stdio as u8).await?;
        if tokio::time::timeout(Duration::from_secs(5), socket.read_u8()).await?? != 1 {
            anyhow::bail!("MCP stdio is disabled by the running daemon");
        }
        let (mut rx, mut tx) = socket.into_split();
        let mut stdin = tokio::io::stdin();
        let mut stdout = tokio::io::stdout();
        let send = async {
            tokio::io::copy(&mut stdin, &mut tx).await?;
            tx.shutdown().await
        };
        let receive = async {
            tokio::io::copy(&mut rx, &mut stdout).await?;
            stdout.flush().await
        };
        // Stop immediately when the daemon closes the response stream instead of
        // waiting forever for EOF on an open interactive stdin.
        tokio::pin!(send);
        tokio::pin!(receive);
        let mut send_done = false;
        loop {
            tokio::select! {
                res = &mut receive => {
                    res?;
                    break;
                }
                res = &mut send, if !send_done => {
                    res?;
                    send_done = true;
                }
            }
        }
        Ok(true)
    }

    pub async fn query(cfg: &MonarrConfig, query: Query) -> Result<Option<Value>> {
        let Some(mut socket) = connect(cfg).await? else {
            return Ok(None);
        };
        tokio::time::timeout(Duration::from_secs(15), async move {
            socket.write_u8(query as u8).await?;
            let mut response = Vec::new();
            socket
                .take(64 * 1024 * 1024)
                .read_to_end(&mut response)
                .await?;
            let value: Value = serde_json::from_slice(&response)?;
            if let Some(msg) = value["error"].as_str() {
                anyhow::bail!("{msg}");
            }
            Ok(Some(value))
        })
        .await?
    }

    pub async fn request(cfg: &MonarrConfig, req: LocalRequest) -> Result<Option<Value>> {
        let Some(mut socket) = connect(cfg).await? else {
            return Ok(None);
        };
        let timeout_secs = match &req {
            LocalRequest::Ecosystem(action) => action.timeout_secs(),
            LocalRequest::DbBackup { .. } | LocalRequest::DbCheck { full: true, .. } => 120,
            _ => 30,
        };
        let payload = serde_json::to_vec(&req)?;
        if payload.len() > MAX_RPC_REQ_BYTES {
            anyhow::bail!("CLI socket request payload exceeds size bound");
        }
        tokio::time::timeout(Duration::from_secs(timeout_secs + 5), async move {
            socket.write_u8(OP_JSON_RPC).await?;
            socket.write_u32(payload.len() as u32).await?;
            socket.write_all(&payload).await?;
            let mut response = Vec::new();
            socket
                .take(64 * 1024 * 1024)
                .read_to_end(&mut response)
                .await?;
            let value: Value = serde_json::from_slice(&response)?;
            if let Some(msg) = value["error"].as_str() {
                anyhow::bail!("{msg}");
            }
            Ok(Some(value))
        })
        .await?
    }

    async fn handle_local_request(
        rt: &MonarrRuntime,
        req: LocalRequest,
    ) -> monarr_core::Result<Value> {
        match req {
            #[cfg(feature = "swarm")]
            LocalRequest::EmbeddedMycelium(request) => request.serve(rt).await,
            LocalRequest::Ecosystem(action) => crate::ecosystem::handle(rt, action)
                .await
                .map_err(|e| monarr_core::MonarrError::Policy(e.to_string())),
            LocalRequest::Check => {
                let (dl_roots, media_roots) = {
                    let cfg = rt.config.read().await;
                    (
                        cfg.storage.download_roots.clone(),
                        cfg.storage.media_roots.clone(),
                    )
                };
                let quick_check = rt.db.quick_check().await?;
                let db_healthy =
                    quick_check.len() == 1 && quick_check[0].eq_ignore_ascii_case("ok");
                let mut status = enrich_status_json_with_probe(rt, rt.status_json().await?).await;
                let preflight = compute_hardlink_preflight(&dl_roots, &media_roots);
                if let Some(obj) = status.as_object_mut() {
                    obj.insert("hardlink_preflight".into(), Value::Array(preflight));
                    obj.insert("db_healthy".into(), Value::Bool(db_healthy));
                    obj.insert("quick_check".into(), json!(quick_check));
                    obj.insert("proxied_via_cli_socket".into(), Value::Bool(true));
                }
                Ok(status)
            }
            LocalRequest::DbCheck { full, telemetry } => {
                let db_path = {
                    let main_db = rt.config.read().await.resolved_db_path();
                    if telemetry {
                        monarr_db::TelemetryDb::sibling_path(&main_db)
                    } else {
                        main_db
                    }
                };
                let rows = if telemetry {
                    if full {
                        rt.telemetry_db.integrity_check().await?
                    } else {
                        rt.telemetry_db.quick_check().await?
                    }
                } else if full {
                    rt.db.integrity_check().await?
                } else {
                    rt.db.quick_check().await?
                };
                let ok = rows.len() == 1 && rows[0].eq_ignore_ascii_case("ok");
                Ok(json!({
                    "db_path": db_path,
                    "database": if telemetry { "telemetry" } else { "main" },
                    "database_kind": if telemetry { "telemetry" } else { "monarr" },
                    "mode": if full { "integrity_check" } else { "quick_check" },
                    "read_only": true,
                    "read_only_recovery": false,
                    "proxied_via_cli_socket": true,
                    "ok": ok,
                    "results": rows,
                }))
            }
            LocalRequest::DbCheckpoint { telemetry } => {
                let db_path = {
                    let main_db = rt.config.read().await.resolved_db_path();
                    if telemetry {
                        monarr_db::TelemetryDb::sibling_path(&main_db)
                    } else {
                        main_db
                    }
                };
                let (busy, log, checkpointed) = if telemetry {
                    rt.telemetry_db.checkpoint_truncate().await?
                } else {
                    rt.db.checkpoint_truncate().await?
                };
                Ok(json!({
                    "db_path": db_path,
                    "database": if telemetry { "telemetry" } else { "main" },
                    "proxied_via_cli_socket": true,
                    "busy": busy,
                    "log_frames": log,
                    "checkpointed_frames": checkpointed,
                }))
            }
            LocalRequest::DbBackup { output, telemetry } => {
                let db_path = {
                    let main_db = rt.config.read().await.resolved_db_path();
                    if telemetry {
                        monarr_db::TelemetryDb::sibling_path(&main_db)
                    } else {
                        main_db
                    }
                };
                if telemetry {
                    rt.telemetry_db.backup_into(&output).await?;
                } else {
                    rt.db.backup_into(&output).await?;
                }
                Ok(json!({
                    "db_path": db_path,
                    "database": if telemetry { "telemetry" } else { "main" },
                    "backup_path": output,
                    "proxied_via_cli_socket": true,
                    "ok": true,
                }))
            }
            LocalRequest::SecretsList => rt.secrets_list().await,
            LocalRequest::SecretsSet { key, payload } => rt.secrets_set(&key, payload).await,
            LocalRequest::SecretsDelete { key } => rt.secrets_delete(&key).await,
            LocalRequest::Drain { stop_intake } => evaluate_drain_status(rt, stop_intake)
                .await
                .map_err(|e| monarr_core::MonarrError::Internal(e.to_string())),
        }
    }

    async fn respond(
        rt: std::sync::Arc<MonarrRuntime>,
        mut client: UnixStream,
        uid: u32,
    ) -> Result<()> {
        if client.peer_cred()?.uid() != uid {
            anyhow::bail!("CLI peer has a different uid");
        }
        let op = tokio::time::timeout(Duration::from_secs(5), client.read_u8()).await??;
        #[cfg(feature = "mcp")]
        if op == Query::Stdio as u8 {
            let cfg = rt.config.read().await.mcp.clone();
            let enabled = cfg.enable_stdio
                && rt
                    .registry
                    .require_enabled(monarr_core::ModuleId::Mcp)
                    .is_ok();
            client.write_u8(u8::from(enabled)).await?;
            if enabled {
                let (rx, tx) = client.into_split();
                let db = rt.db.clone();
                let server = monarr_mcp::McpServer::with_config_and_db(rt, cfg, db);
                server
                    .serve_stdio_streams(tokio::io::BufReader::new(rx), tx)
                    .await?;
            }
            return Ok(());
        }
        if op == OP_JSON_RPC {
            let len =
                tokio::time::timeout(Duration::from_secs(5), client.read_u32()).await?? as usize;
            if len == 0 || len > MAX_RPC_REQ_BYTES {
                anyhow::bail!("invalid CLI RPC frame size");
            }
            let mut req_buf = vec![0u8; len];
            tokio::time::timeout(Duration::from_secs(5), client.read_exact(&mut req_buf)).await??;
            let req: LocalRequest = serde_json::from_slice(&req_buf)?;
            let timeout_secs = match &req {
                LocalRequest::Ecosystem(action) => action.timeout_secs(),
                LocalRequest::DbBackup { .. } | LocalRequest::DbCheck { full: true, .. } => 120,
                _ => 30,
            };
            tokio::time::timeout(Duration::from_secs(timeout_secs), async {
                let value = handle_local_request(&rt, req)
                    .await
                    .unwrap_or_else(|err| json!({ "error": err.to_string() }));
                client.write_all(&serde_json::to_vec(&value)?).await?;
                Ok::<(), anyhow::Error>(())
            })
            .await??;
            return Ok(());
        }
        tokio::time::timeout(Duration::from_secs(15), async {
            let result = match op {
                n if n == Query::Status as u8 => {
                    let modules = rt.list_modules().await;
                    match rt.status_json().await {
                        Ok(raw_status) => {
                            let status = enrich_status_json_with_probe(&rt, raw_status).await;
                            Ok(json!({ "status": status, "modules": modules }))
                        }
                        Err(e) => Err(e),
                    }
                }
                n if n == Query::Modules as u8 => Ok(json!({ "modules": rt.list_modules().await })),
                n if n == Query::Transfers as u8 => rt.list_transfers().await.map(|v| json!(v)),
                n if n == Query::GuardianAudit as u8 => rt.guardian_audit().await,
                _ => return Ok(()),
            };
            let value = result.unwrap_or_else(|err| json!({ "error": err.to_string() }));
            client.write_all(&serde_json::to_vec(&value)?).await?;
            Ok(())
        })
        .await?
    }

    pub async fn start(rt: &std::sync::Arc<MonarrRuntime>) -> Result<()> {
        let path = path(&*rt.config.read().await, true)?;
        // Only retire a stale socket after acquiring the DB lock. Never unlink a
        // regular file, symlink or active listener.
        let uid = local_uid()?;
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            let mut parent_meta = std::fs::symlink_metadata(parent)?;
            if !parent_meta.is_dir() || parent_meta.uid() != uid {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "unsafe CLI socket parent directory",
                )
                .into());
            }
            if parent_meta.mode() & 0o077 != 0 {
                std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))?;
                parent_meta = std::fs::symlink_metadata(parent)?;
                if parent_meta.mode() & 0o077 != 0 {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "CLI socket parent directory retained group/other permissions after chmod 0700",
                    )
                    .into());
                }
            }
        }
        if std::fs::symlink_metadata(&path)
            .is_ok_and(|m| m.file_type().is_socket() && m.uid() == uid)
            && UnixStream::connect(&path)
                .await
                .is_err_and(|e| e.kind() == std::io::ErrorKind::ConnectionRefused)
        {
            std::fs::remove_file(&path)?;
        }
        let listener = UnixListener::bind(&path)?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        let meta = std::fs::symlink_metadata(&path)?;
        let server = rt.clone();
        let task = tokio::spawn(async move {
            let mut clients = tokio::task::JoinSet::new();
            loop {
                tokio::select! {
                    _ = server.core_cancel.cancelled() => break,
                    _ = clients.join_next(), if !clients.is_empty() => {},
                    result = listener.accept(), if clients.len() < 16 => match result {
                        Ok((client, _)) => { clients.spawn(respond(server.clone(), client, uid)); }
                        Err(error) => {
                            tracing::warn!(%error, "CLI socket stopped");
                            break;
                        }
                    }
                }
            }
            if std::fs::symlink_metadata(&path)
                .is_ok_and(|m| m.ino() == meta.ino() && m.dev() == meta.dev())
            {
                let _ = std::fs::remove_file(path);
            }
        });
        rt.register_core_task("local_status", task).await;
        Ok(())
    }
}

#[cfg(all(unix, feature = "mcp"))]
pub use unix::forward_stdio;
#[cfg(all(unix, feature = "swarm"))]
pub use unix::is_running;
#[cfg(unix)]
pub use unix::{query, request, start};

#[cfg(not(unix))]
pub async fn query(_cfg: &MonarrConfig, _query: Query) -> Result<Option<Value>> {
    Ok(None)
}

#[cfg(not(unix))]
pub async fn request(_cfg: &MonarrConfig, _req: LocalRequest) -> Result<Option<Value>> {
    Ok(None)
}
