//! Local CLI queries and a same-user stdio relay while the daemon owns SQLite's exclusive lock.
use super::*;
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
        tokio::time::timeout(Duration::from_secs(15), async {
            let result = match op {
                n if n == Query::Status as u8 => {
                    let modules = rt.list_modules().await;
                    rt.status_json()
                        .await
                        .map(|status| json!({ "status": status, "modules": modules }))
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
#[cfg(unix)]
pub use unix::{query, start};

#[cfg(not(unix))]
pub async fn query(_cfg: &MonarrConfig, _query: Query) -> Result<Option<Value>> {
    Ok(None)
}
