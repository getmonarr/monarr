#![forbid(unsafe_code)]

mod config;
mod control;
mod http;
mod qbit;

#[cfg(target_env = "musl")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

use anyhow::{bail, Context, Result};
use base64::Engine as _;
use clap::{Parser, Subcommand};
use config::{render_annotated_example_toml_with_options, StandaloneBtConfig};
use control::StandaloneBtControlPlane;
use http::{build_router, HttpState};
use monarr_core::EventBus;
use monarr_db::Database;
use monarr_mcp::{McpServer, MAX_MCP_MESSAGE_BYTES};
use monarr_metainfo::metainfo::MAX_TORRENT_BYTES;
use monarr_storage::StorageEngine;
use rand::RngCore;
use serde_json::{json, Value};
use std::io::Write as _;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

fn cli_version_string() -> &'static str {
    let (ua, prefix) = monarr_bt::policy::compiled_wire_identity().unwrap_or_else(|_| {
        (
            monarr_bt::policy::ENGINE_WIRE_UA.to_string(),
            "-MN0100-".to_string(),
        )
    });
    Box::leak(
        format!(
            "{} (wire: {}, peer_id: {})",
            env!("CARGO_PKG_VERSION"),
            ua,
            prefix
        )
        .into_boxed_str(),
    )
}

#[derive(Parser)]
#[command(
    name = "monarr-bt",
    version = cli_version_string(),
    about = "Standalone private-tracker BitTorrent daemon and MCP control plane (zero DHT/PEX/LSD)"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Initialize standalone configuration (0600) and data directories (0700)
    Init {
        /// Directory to store monarr-bt.toml, SQLite DB, downloads, and resume state
        #[arg(long, default_value = "./monarr-bt-data")]
        dir: PathBuf,
        /// Overwrite an existing monarr-bt.toml file
        #[arg(long)]
        force: bool,
        /// Enable the optional qBittorrent WebAPI v2 compatibility server in generated config
        #[arg(long)]
        qbit: bool,
        /// Optional URL base prefix for the qBittorrent WebAPI v2 server (e.g. "/qbit")
        #[arg(long, default_value = "")]
        qbit_url_base: String,
    },
    /// Validate monarr-bt.toml configuration and security boundaries
    VerifyConfig {
        /// Path to monarr-bt.toml
        #[arg(
            short,
            long,
            default_value = "monarr-bt.toml",
            env = "MONARR_BT_CONFIG"
        )]
        config: PathBuf,
    },
    /// Run the standalone BitTorrent + Streamable HTTP MCP daemon
    Serve {
        /// Path to monarr-bt.toml
        #[arg(
            short,
            long,
            default_value = "monarr-bt.toml",
            env = "MONARR_BT_CONFIG"
        )]
        config: PathBuf,
        /// Enable the qBittorrent WebAPI v2 compatibility server at runtime
        #[arg(long, conflicts_with = "no_qbit")]
        qbit: bool,
        /// Disable the qBittorrent WebAPI v2 compatibility server at runtime
        #[arg(long, conflicts_with = "qbit")]
        no_qbit: bool,
    },
    /// Run MCP JSON-RPC 2.0 over stdio (embedded engine or --connect bridge to a running daemon)
    Mcp {
        /// Path to monarr-bt.toml
        #[arg(
            short,
            long,
            default_value = "monarr-bt.toml",
            env = "MONARR_BT_CONFIG"
        )]
        config: PathBuf,
        /// Optional HTTP URL of a running monarr-bt daemon (avoids opening SQLite exclusively)
        #[arg(long, env = "MONARR_BT_URL")]
        connect: Option<String>,
    },
    /// Query live status from a running monarr-bt daemon over HTTP
    Status {
        /// Path to monarr-bt.toml
        #[arg(
            short,
            long,
            default_value = "monarr-bt.toml",
            env = "MONARR_BT_CONFIG"
        )]
        config: PathBuf,
        /// Override running daemon base HTTP URL
        #[arg(long, env = "MONARR_BT_URL")]
        url: Option<String>,
    },
    /// Run live security, SQLite, disk, and engine diagnostics against a running daemon over HTTP
    Doctor {
        /// Path to monarr-bt.toml
        #[arg(
            short,
            long,
            default_value = "monarr-bt.toml",
            env = "MONARR_BT_CONFIG"
        )]
        config: PathBuf,
        /// Override running daemon base HTTP URL
        #[arg(long, env = "MONARR_BT_URL")]
        url: Option<String>,
    },
    /// Add a private .torrent file to a running monarr-bt daemon over HTTP MCP
    Add {
        /// Path to a private=1 .torrent file
        torrent_file: PathBuf,
        /// Path to monarr-bt.toml
        #[arg(
            short,
            long,
            default_value = "monarr-bt.toml",
            env = "MONARR_BT_CONFIG"
        )]
        config: PathBuf,
        /// Override running daemon base HTTP URL
        #[arg(long, env = "MONARR_BT_URL")]
        url: Option<String>,
        /// Optional category label
        #[arg(long)]
        category: Option<String>,
        /// Add transfer in paused state
        #[arg(long)]
        paused: bool,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    match cli.command {
        Commands::Init {
            dir,
            force,
            qbit,
            qbit_url_base,
        } => cmd_init(&dir, force, qbit, &qbit_url_base),
        Commands::VerifyConfig { config } => cmd_verify_config(&config),
        Commands::Serve {
            config,
            qbit,
            no_qbit,
        } => {
            let qbit_override = if qbit {
                Some(true)
            } else if no_qbit {
                Some(false)
            } else {
                None
            };
            cmd_serve(&config, qbit_override).await
        }
        Commands::Mcp { config, connect } => cmd_mcp(&config, connect.as_deref()).await,
        Commands::Status { config, url } => cmd_status(&config, url.as_deref()).await,
        Commands::Doctor { config, url } => cmd_doctor(&config, url.as_deref()).await,
        Commands::Add {
            torrent_file,
            config,
            url,
            category,
            paused,
        } => cmd_add(&torrent_file, &config, url.as_deref(), category, paused).await,
    }
}

fn init_tracing(log_format: &str) {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    if log_format.eq_ignore_ascii_case("json") {
        let _ = tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_writer(std::io::stderr)
            .json()
            .try_init();
    } else {
        let _ = tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_writer(std::io::stderr)
            .try_init();
    }
}

fn ensure_dir_0700(path: &Path) -> Result<()> {
    std::fs::create_dir_all(path)
        .with_context(|| format!("failed to create directory '{}'", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
            .with_context(|| format!("failed to chmod 0700 '{}'", path.display()))?;
    }
    Ok(())
}

fn write_file_0600_atomic(path: &Path, content: &str) -> Result<()> {
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            bail!("refusing to write through symlink '{}'", path.display());
        }
    }
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("monarr-bt.toml");
    let tmp_path = parent.join(format!(".{file_name}.tmp.{}", std::process::id()));

    #[cfg(unix)]
    let mut file = {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp_path)
            .with_context(|| format!("failed to open temp config '{}'", tmp_path.display()))?
    };
    #[cfg(not(unix))]
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&tmp_path)
        .with_context(|| format!("failed to open temp config '{}'", tmp_path.display()))?;

    file.write_all(content.as_bytes())?;
    file.sync_all()?;
    drop(file);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(0o600))?;
    }
    std::fs::rename(&tmp_path, path)
        .with_context(|| format!("failed to install config '{}'", path.display()))?;
    Ok(())
}

fn generate_hex_token_32() -> String {
    let mut raw = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut raw);
    hex::encode(raw)
}

fn cmd_init(dir: &Path, force: bool, qbit: bool, qbit_url_base: &str) -> Result<()> {
    if monarr_bt::PUBLIC_DISCOVERY_COMPILED {
        bail!("refusing init: binary was compiled with bt-public-discovery enabled");
    }

    let abs_dir = if dir.is_absolute() {
        dir.to_path_buf()
    } else {
        std::env::current_dir()?.join(dir)
    };
    let config_path = abs_dir.join("monarr-bt.toml");

    if let Ok(meta) = std::fs::symlink_metadata(&config_path) {
        if meta.file_type().is_symlink() {
            bail!(
                "refusing to write config through symlink '{}'",
                config_path.display()
            );
        }
        if !force {
            bail!(
                "config '{}' already exists (pass --force to overwrite)",
                config_path.display()
            );
        }
    }

    ensure_dir_0700(&abs_dir)?;
    ensure_dir_0700(&abs_dir.join("downloads"))?;
    ensure_dir_0700(&abs_dir.join("bt-resume"))?;

    let token = generate_hex_token_32();
    let rendered =
        render_annotated_example_toml_with_options(&token, &abs_dir, qbit, qbit_url_base);
    // Self-verify generated TOML before writing to disk.
    let parsed_cfg = StandaloneBtConfig::from_toml_str(&rendered)
        .context("generated config failed validation")?;
    write_file_0600_atomic(&config_path, &rendered)?;

    let cfg_str = config_path.display().to_string();
    let http_snippet = serde_json::to_string_pretty(&json!({
        "mcpServers": {
            "monarr-bt": {
                "serverUrl": "http://127.0.0.1:8790/mcp",
                "headers": {
                    "Authorization": format!("Bearer {token}")
                }
            }
        }
    }))?;
    let stdio_connect_snippet = serde_json::to_string_pretty(&json!({
        "mcpServers": {
            "monarr-bt": {
                "command": "monarr-bt",
                "args": [
                    "mcp",
                    "--connect",
                    "http://127.0.0.1:8790/mcp",
                    "--config",
                    cfg_str
                ]
            }
        }
    }))?;
    let stdio_embedded_snippet = serde_json::to_string_pretty(&json!({
        "mcpServers": {
            "monarr-bt": {
                "command": "monarr-bt",
                "args": [
                    "mcp",
                    "--config",
                    config_path.display().to_string()
                ]
            }
        }
    }))?;

    println!("Initialized monarr-bt standalone workspace:");
    println!("  Data directory : {} (0700)", abs_dir.display());
    println!("  Config file    : {} (0600)", config_path.display());
    println!();
    println!("1) Start daemon:");
    println!("   monarr-bt serve --config {}", config_path.display());
    println!();
    println!("2) Streamable HTTP mcp_config.json (when running `monarr-bt serve`):");
    println!("{http_snippet}");
    println!();
    println!("3) Stdio bridge mcp_config.json (connects to running `monarr-bt serve`):");
    println!("{stdio_connect_snippet}");
    println!();
    println!("4) Standalone embedded stdio mcp_config.json (when `serve` is NOT running):");
    println!("{stdio_embedded_snippet}");

    if qbit {
        let base_display = if parsed_cfg.qbit.url_base.is_empty() {
            "(empty)"
        } else {
            parsed_cfg.qbit.url_base.as_str()
        };
        println!();
        println!("5) Sonarr / Radarr Download Client (qBittorrent):");
        println!("   Host     : 127.0.0.1");
        println!("   Port     : 8790");
        println!("   URL Base : {base_display}");
        println!("   Username : {}", parsed_cfg.qbit.username);
        println!("   Password : {token}");
        println!();
        println!("6) cross-seed config.js snippet:");
        println!(
            "   torrentClients: [\"qbittorrent:http://{}:{token}@127.0.0.1:8790{}\"],",
            parsed_cfg.qbit.username, parsed_cfg.qbit.url_base
        );
    } else {
        println!();
        println!("Hint: Pass --qbit (or run `monarr-bt serve --qbit`) to enable the qBittorrent WebAPI v2 endpoint for Sonarr/Radarr and cross-seed.");
    }

    Ok(())
}

fn cmd_verify_config(config_path: &Path) -> Result<()> {
    let cfg = StandaloneBtConfig::load(config_path)?;
    let redacted = cfg.to_redacted_json()?;
    println!("{}", serde_json::to_string_pretty(&redacted)?);
    Ok(())
}

struct StandaloneEngineBundle {
    control: Arc<StandaloneBtControlPlane>,
    mcp: Arc<McpServer>,
    db: Database,
    cfg: StandaloneBtConfig,
}

async fn boot_standalone_bundle(
    config_path: &Path,
    qbit_override: Option<bool>,
) -> Result<StandaloneEngineBundle> {
    let mut cfg = StandaloneBtConfig::load(config_path)?;
    if let Some(enabled) = qbit_override {
        cfg.qbit.enabled = enabled;
        cfg.validate()?;
    }
    ensure_dir_0700(&cfg.daemon.data_dir)?;
    std::fs::create_dir_all(&cfg.bt.download_dir).with_context(|| {
        format!(
            "failed to create download directory '{}'",
            cfg.bt.download_dir.display()
        )
    })?;
    ensure_dir_0700(&cfg.bt.resume_dir)?;

    let db = Database::open(&cfg.db_path())?;
    let storage = StorageEngine::new(db.clone());
    let events = EventBus::default();
    let root_cancel = CancellationToken::new();

    let control =
        StandaloneBtControlPlane::new(cfg.clone(), db.clone(), storage, events, root_cancel)
            .await?;

    let mcp = Arc::new(McpServer::with_config_and_db(
        control.clone(),
        cfg.mcp.clone(),
        db.clone(),
    ));
    control.registry.start_enabled().await;

    Ok(StandaloneEngineBundle {
        control,
        mcp,
        db,
        cfg,
    })
}

async fn shutdown_standalone_bundle(bundle: &StandaloneEngineBundle) {
    bundle
        .control
        .registry
        .shutdown_all(Duration::from_secs(15))
        .await;
    match tokio::time::timeout(Duration::from_secs(3), bundle.db.checkpoint_truncate()).await {
        Ok(Ok((busy, log, checkpointed))) => {
            info!(
                busy,
                log, checkpointed, "SQLite WAL truncated on graceful shutdown"
            );
        }
        Ok(Err(e)) => {
            warn!(error = %e, "SQLite WAL checkpoint on shutdown failed");
        }
        Err(_) => {
            warn!("SQLite WAL checkpoint timed out on shutdown");
        }
    }
}

async fn cmd_serve(config_path: &Path, qbit_override: Option<bool>) -> Result<()> {
    let mut cfg_peek = StandaloneBtConfig::load(config_path)?;
    if let Some(enabled) = qbit_override {
        cfg_peek.qbit.enabled = enabled;
        cfg_peek.validate()?;
    }
    init_tracing(&cfg_peek.daemon.log_format);

    let bundle = boot_standalone_bundle(config_path, qbit_override).await?;
    let http_addr = bundle.cfg.parse_http_bind()?;
    let state = HttpState::new(
        Arc::clone(&bundle.control),
        Arc::clone(&bundle.mcp),
        Some(config_path.to_path_buf()),
    );
    let router = build_router(state, &bundle.cfg);
    let listener = TcpListener::bind(http_addr)
        .await
        .with_context(|| format!("failed to bind HTTP listener on {http_addr}"))?;

    info!(
        http_bind = %http_addr,
        bt_listen = %bundle.cfg.bt.listen_addr,
        require_private_torrents = bundle.cfg.daemon.require_private_torrents,
        public_discovery_compiled = monarr_bt::PUBLIC_DISCOVERY_COMPILED,
        qbit_enabled = bundle.cfg.qbit.enabled,
        qbit_url_base = %bundle.cfg.qbit.url_base,
        "monarr-bt standalone daemon started"
    );

    let serve_res =
        serve_http_with_bounded_drain(listener, router, shutdown_signal(), Duration::from_secs(5))
            .await;

    info!("shutdown signal received; draining BT engine and WAL");
    shutdown_standalone_bundle(&bundle).await;
    serve_res
}

async fn serve_http_with_bounded_drain<F>(
    listener: TcpListener,
    router: axum::Router,
    shutdown_fut: F,
    drain_timeout: Duration,
) -> Result<()>
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    let server_shutdown = CancellationToken::new();
    let server_shutdown_child = server_shutdown.clone();
    let mut serve_task = tokio::spawn(async move {
        axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async move {
            server_shutdown_child.cancelled().await;
        })
        .await
    });

    tokio::select! {
        res = &mut serve_task => {
            return res
                .context("HTTP server task panicked")?
                .context("HTTP server failed");
        }
        () = shutdown_fut => {
            server_shutdown.cancel();
        }
    }

    match tokio::time::timeout(drain_timeout, &mut serve_task).await {
        Ok(joined) => joined
            .context("HTTP server task panicked")?
            .context("HTTP server failed")?,
        Err(_) => {
            warn!(
                drain_timeout_secs = drain_timeout.as_secs(),
                "HTTP server graceful drain timed out; aborting remaining connections"
            );
            serve_task.abort();
            let _ = serve_task.await;
        }
    }
    Ok(())
}

fn build_http_client(target_url: &str) -> Result<reqwest::Client> {
    let parsed = url::Url::parse(target_url)
        .with_context(|| format!("invalid target URL '{target_url}'"))?;
    let is_loopback = parsed.host_str().is_some_and(|h| {
        h.eq_ignore_ascii_case("localhost") || h == "127.0.0.1" || h == "::1" || h == "[::1]"
    });
    let mut builder = reqwest::Client::builder().timeout(Duration::from_secs(30));
    if is_loopback {
        builder = builder.no_proxy();
    }
    builder.build().context("failed to build HTTP client")
}

fn resolve_connect_token(config_path: &Path) -> Result<Option<String>> {
    if let Ok(env_tok) = std::env::var("MONARR_BT_TOKEN") {
        let trimmed = env_tok.trim().to_string();
        if !trimmed.is_empty() {
            return Ok(Some(trimmed));
        }
    }
    if config_path.exists() {
        let cfg = StandaloneBtConfig::load(config_path)?;
        return Ok(cfg
            .mcp
            .auth_token
            .as_ref()
            .filter(|s| !s.is_empty())
            .map(|s| s.expose_secret().to_string()));
    }
    Ok(None)
}

fn resolve_remote_target(
    config_path: &Path,
    url_override: Option<&str>,
    default_path: &str,
) -> Result<(String, Option<String>)> {
    let token = resolve_connect_token(config_path)?;
    let base_url = if let Some(raw) = url_override {
        let trimmed = raw.trim().trim_end_matches('/');
        if trimmed.is_empty() {
            bail!("--url must not be empty");
        }
        trimmed.to_string()
    } else {
        let cfg = StandaloneBtConfig::load(config_path)?;
        cfg.local_http_base_url()?
    };

    let mut parsed =
        url::Url::parse(&base_url).with_context(|| format!("invalid URL '{base_url}'"))?;
    if !default_path.is_empty() {
        if parsed.path().is_empty() || parsed.path() == "/" {
            parsed.set_path(default_path);
        }
    } else {
        parsed.set_path("");
    }
    Ok((parsed.to_string().trim_end_matches('/').to_string(), token))
}

fn resolve_mcp_connect_url(raw_url: &str, config_path: &Path) -> Result<String> {
    let mut parsed = url::Url::parse(raw_url.trim())
        .with_context(|| format!("invalid --connect URL '{raw_url}'"))?;
    if parsed.path().is_empty() || parsed.path() == "/" {
        let fallback_path = if config_path.exists() {
            StandaloneBtConfig::load(config_path)
                .map(|c| c.mcp.http_path)
                .unwrap_or_else(|_| "/mcp".to_string())
        } else {
            "/mcp".to_string()
        };
        parsed.set_path(&fallback_path);
    }
    Ok(parsed.to_string())
}

enum BoundedLine {
    Eof,
    TooLarge,
    Line(Vec<u8>),
}

async fn read_bounded_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> std::io::Result<BoundedLine> {
    let mut out = Vec::new();
    let mut oversized = false;
    loop {
        let buf = reader.fill_buf().await?;
        if buf.is_empty() {
            return Ok(if out.is_empty() && !oversized {
                BoundedLine::Eof
            } else if oversized {
                BoundedLine::TooLarge
            } else {
                BoundedLine::Line(out)
            });
        }
        if let Some(nl_pos) = buf.iter().position(|&b| b == b'\n') {
            if !oversized && out.len().saturating_add(nl_pos) <= max_bytes {
                out.extend_from_slice(&buf[..nl_pos]);
            } else {
                oversized = true;
            }
            reader.consume(nl_pos + 1);
            return Ok(if oversized {
                BoundedLine::TooLarge
            } else {
                BoundedLine::Line(out)
            });
        }
        if !oversized {
            if out.len().saturating_add(buf.len()) <= max_bytes {
                out.extend_from_slice(buf);
            } else {
                out.clear();
                oversized = true;
            }
        }
        let n = buf.len();
        reader.consume(n);
    }
}

pub async fn bridge_stdio_to_http_mcp<R, W>(
    reader: R,
    mut writer: W,
    endpoint_url: &str,
    auth_token: Option<&str>,
    client: &reqwest::Client,
) -> Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut buf_reader = reader;
    loop {
        match read_bounded_line(&mut buf_reader, MAX_MCP_MESSAGE_BYTES).await? {
            BoundedLine::Eof => break,
            BoundedLine::TooLarge => {
                let err_resp = json!({
                    "jsonrpc": "2.0",
                    "id": Value::Null,
                    "error": {
                        "code": -32600,
                        "message": format!("invalid request: MCP stdio frame exceeds {MAX_MCP_MESSAGE_BYTES} byte limit")
                    }
                });
                writer.write_all(format!("{err_resp}\n").as_bytes()).await?;
                writer.flush().await?;
            }
            BoundedLine::Line(raw) => {
                if raw.iter().all(u8::is_ascii_whitespace) {
                    continue;
                }
                let req_id = serde_json::from_slice::<Value>(&raw)
                    .ok()
                    .and_then(|v| v.get("id").cloned())
                    .unwrap_or(Value::Null);

                let mut req = client
                    .post(endpoint_url)
                    .header(reqwest::header::CONTENT_TYPE, "application/json")
                    .body(raw);
                if let Some(tok) = auth_token {
                    req = req.bearer_auth(tok);
                }
                match req.send().await {
                    Ok(resp) => {
                        let status = resp.status();
                        if status == reqwest::StatusCode::ACCEPTED
                            || status == reqwest::StatusCode::NO_CONTENT
                        {
                            continue;
                        }
                        let body_bytes = resp.bytes().await.unwrap_or_default();
                        if status.is_success() {
                            if body_bytes.iter().all(u8::is_ascii_whitespace) {
                                continue;
                            }
                            if let Ok(parsed) = serde_json::from_slice::<Value>(&body_bytes) {
                                let line = serde_json::to_string(&parsed)?;
                                writer.write_all(line.as_bytes()).await?;
                                writer.write_all(b"\n").await?;
                                writer.flush().await?;
                            } else {
                                writer.write_all(&body_bytes).await?;
                                writer.write_all(b"\n").await?;
                                writer.flush().await?;
                            }
                        } else {
                            let detail = String::from_utf8_lossy(&body_bytes);
                            let safe_detail = monarr_core::secret::redact_embedded_urls(&detail);
                            let err_resp = json!({
                                "jsonrpc": "2.0",
                                "id": req_id,
                                "error": {
                                    "code": -32000,
                                    "message": format!("HTTP {status} from MCP server: {safe_detail}")
                                }
                            });
                            writer.write_all(format!("{err_resp}\n").as_bytes()).await?;
                            writer.flush().await?;
                        }
                    }
                    Err(e) => {
                        let safe_err = monarr_core::secret::redact_embedded_urls(&e.to_string());
                        let err_resp = json!({
                            "jsonrpc": "2.0",
                            "id": req_id,
                            "error": {
                                "code": -32000,
                                "message": format!("MCP HTTP bridge request failed: {safe_err}")
                            }
                        });
                        writer.write_all(format!("{err_resp}\n").as_bytes()).await?;
                        writer.flush().await?;
                    }
                }
            }
        }
    }
    Ok(())
}

async fn run_mcp_stdio_until_shutdown<F>(mcp: Arc<McpServer>, shutdown_fut: F) -> Result<()>
where
    F: std::future::Future<Output = ()>,
{
    tokio::select! {
        res = mcp.serve_stdio() => res.map_err(Into::into),
        () = shutdown_fut => {
            info!("shutdown signal received; stopping embedded MCP stdio server");
            Ok(())
        }
    }
}

async fn cmd_mcp(config_path: &Path, connect: Option<&str>) -> Result<()> {
    if let Some(raw_url) = connect {
        init_tracing("pretty");
        let endpoint = resolve_mcp_connect_url(raw_url, config_path)?;
        let token = resolve_connect_token(config_path)?;
        let client = build_http_client(&endpoint)?;
        let stdin = BufReader::new(tokio::io::stdin());
        let stdout = tokio::io::stdout();
        return bridge_stdio_to_http_mcp(stdin, stdout, &endpoint, token.as_deref(), &client).await;
    }

    let cfg_peek = StandaloneBtConfig::load(config_path)?;
    init_tracing(&cfg_peek.daemon.log_format);
    if !cfg_peek.mcp.enable_stdio {
        bail!("MCP over stdio is disabled by [mcp].enable_stdio = false");
    }

    let bundle = boot_standalone_bundle(config_path, None).await?;
    let res = run_mcp_stdio_until_shutdown(Arc::clone(&bundle.mcp), shutdown_signal()).await;
    shutdown_standalone_bundle(&bundle).await;
    res
}

async fn parse_http_json_response(url: &str, resp: reqwest::Response) -> Result<Value> {
    let status = resp.status();
    let raw = resp
        .bytes()
        .await
        .with_context(|| format!("failed to read HTTP {status} response from {url}"))?;
    if !status.is_success() {
        let snippet_raw = String::from_utf8_lossy(&raw[..raw.len().min(512)]);
        let safe_snippet = monarr_core::secret::redact_audit_detail(snippet_raw.trim());
        if safe_snippet.is_empty() {
            bail!("HTTP {status} from {url}");
        }
        bail!("HTTP {status} from {url}: {safe_snippet}");
    }
    serde_json::from_slice(&raw)
        .with_context(|| format!("invalid JSON response from {url} (HTTP {status})"))
}

async fn get_authed_json(url: &str, token: Option<&str>) -> Result<Value> {
    let client = build_http_client(url)?;
    let mut req = client.get(url);
    if let Some(tok) = token {
        req = req.bearer_auth(tok);
    }
    let resp = req
        .send()
        .await
        .with_context(|| format!("failed to reach monarr-bt daemon at {url}"))?;
    parse_http_json_response(url, resp).await
}

async fn post_mcp_tool(
    mcp_url: &str,
    token: Option<&str>,
    tool_name: &str,
    arguments: Value,
) -> Result<Value> {
    let rpc = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": tool_name,
            "arguments": arguments,
        }
    });

    let client = build_http_client(mcp_url)?;
    let mut req = client
        .post(mcp_url)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .json(&rpc);
    if let Some(tok) = token {
        req = req.bearer_auth(tok);
    }
    let resp = req
        .send()
        .await
        .with_context(|| format!("failed to reach monarr-bt MCP endpoint at {mcp_url}"))?;
    let payload = parse_http_json_response(mcp_url, resp).await?;
    if let Some(err) = payload.get("error") {
        bail!("MCP error: {err}");
    }
    let result = payload.get("result").cloned().unwrap_or(Value::Null);
    if result.get("isError").and_then(Value::as_bool) == Some(true) {
        let msg = result
            .pointer("/structuredContent/message")
            .and_then(Value::as_str)
            .or_else(|| result.pointer("/content/0/text").and_then(Value::as_str))
            .unwrap_or("transfer add failed");
        bail!("{msg}");
    }
    Ok(result.get("structuredContent").cloned().unwrap_or(result))
}

async fn cmd_status(config_path: &Path, url_override: Option<&str>) -> Result<()> {
    let (base_url, token) = resolve_remote_target(config_path, url_override, "")?;
    let endpoint = format!("{base_url}/api/v1/status");
    let body = get_authed_json(&endpoint, token.as_deref()).await?;
    println!("{}", serde_json::to_string_pretty(&body)?);
    Ok(())
}

async fn cmd_doctor(config_path: &Path, url_override: Option<&str>) -> Result<()> {
    let (base_url, token) = resolve_remote_target(config_path, url_override, "")?;
    let endpoint = format!("{base_url}/api/v1/doctor");
    let body = get_authed_json(&endpoint, token.as_deref()).await?;
    println!("{}", serde_json::to_string_pretty(&body)?);
    if body.get("ok").and_then(Value::as_bool) != Some(true) {
        bail!("doctor reported unhealthy status");
    }
    Ok(())
}

async fn cmd_add(
    torrent_file: &Path,
    config_path: &Path,
    url_override: Option<&str>,
    category: Option<String>,
    paused: bool,
) -> Result<()> {
    let meta = tokio::fs::metadata(torrent_file)
        .await
        .with_context(|| format!("failed to stat '{}'", torrent_file.display()))?;
    if meta.len() as usize > MAX_TORRENT_BYTES {
        bail!(
            "torrent file '{}' exceeds {} byte limit",
            torrent_file.display(),
            MAX_TORRENT_BYTES
        );
    }
    let raw = tokio::fs::read(torrent_file)
        .await
        .with_context(|| format!("failed to read '{}'", torrent_file.display()))?;
    let b64 = base64::engine::general_purpose::STANDARD.encode(&raw);

    let (mcp_url, token) = if let Some(raw_url) = url_override {
        (
            resolve_mcp_connect_url(raw_url, config_path)?,
            resolve_connect_token(config_path)?,
        )
    } else {
        let cfg = StandaloneBtConfig::load(config_path)?;
        let base = cfg.local_http_base_url()?;
        let tok = resolve_connect_token(config_path)?;
        (format!("{base}{}", cfg.mcp.http_path), tok)
    };

    let mut arguments = json!({
        "torrent_base64": b64,
        "paused": paused,
    });
    if let Some(cat) = category {
        if let Some(obj) = arguments.as_object_mut() {
            obj.insert("category".into(), Value::String(cat));
        }
    }

    let out = post_mcp_tool(&mcp_url, token.as_deref(), "monarr_transfer_add", arguments).await?;
    println!("{}", serde_json::to_string_pretty(&out)?);
    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use monarr_core::{
        AddTransferRequest, DeletePolicy, ModuleId, MonarrError, SecretString, TransferAction,
        TransferSource,
    };
    use monarr_kernel::ControlPlane;
    use monarr_metainfo::bencode::BencodeValue;
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static TEST_COUNTER: AtomicUsize = AtomicUsize::new(0);

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(label: &str) -> Self {
            let seq = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "monarr-bt-cli-test-{label}-{}-{seq}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("create test tempdir");
            Self { path }
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    fn sample_torrent_bytes(name: &str, announce: &str, private: bool) -> Vec<u8> {
        let mut info = BTreeMap::new();
        info.insert(
            b"name".to_vec(),
            BencodeValue::Bytes(name.as_bytes().to_vec()),
        );
        info.insert(b"length".to_vec(), BencodeValue::Int(16));
        info.insert(b"piece length".to_vec(), BencodeValue::Int(16384));
        info.insert(b"pieces".to_vec(), BencodeValue::Bytes(vec![0xAA; 20]));
        if private {
            info.insert(b"private".to_vec(), BencodeValue::Int(1));
        }
        let mut root = BTreeMap::new();
        root.insert(
            b"announce".to_vec(),
            BencodeValue::Bytes(announce.as_bytes().to_vec()),
        );
        root.insert(b"info".to_vec(), BencodeValue::Dict(info));
        BencodeValue::Dict(root).encode()
    }

    async fn build_test_harness_with_qbit(
        tmp: &TempDirGuard,
        mcp_token: Option<&str>,
        qbit_enabled: bool,
        qbit_password: Option<&str>,
        qbit_url_base: &str,
    ) -> (Arc<StandaloneBtControlPlane>, Arc<McpServer>, axum::Router) {
        let mut cfg = StandaloneBtConfig::default();
        cfg.daemon.data_dir = tmp.path.join("data");
        cfg.bt.download_dir = tmp.path.join("downloads");
        cfg.bt.resume_dir = tmp.path.join("resume");
        cfg.bt.listen_addr = "127.0.0.1:0".to_string();
        cfg.daemon.download_roots = vec![cfg.bt.download_dir.clone()];
        cfg.mcp.auth_token = mcp_token.map(SecretString::new);
        cfg.qbit.enabled = qbit_enabled;
        cfg.qbit.password = qbit_password.map(SecretString::new);
        cfg.qbit.url_base = qbit_url_base.to_string();
        cfg.validate().expect("test config validates");

        std::fs::create_dir_all(&cfg.daemon.data_dir).unwrap();
        std::fs::create_dir_all(&cfg.bt.download_dir).unwrap();
        std::fs::create_dir_all(&cfg.bt.resume_dir).unwrap();

        let db = Database::open(&cfg.db_path()).expect("open db");
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let cancel = CancellationToken::new();

        let control =
            StandaloneBtControlPlane::new(cfg.clone(), db.clone(), storage, events, cancel)
                .await
                .expect("build control plane");
        let mcp = Arc::new(McpServer::with_config_and_db(
            control.clone(),
            cfg.mcp.clone(),
            db,
        ));
        let router = build_router(
            HttpState::new(Arc::clone(&control), Arc::clone(&mcp), None),
            &cfg,
        );
        (control, mcp, router)
    }

    async fn build_test_harness(
        tmp: &TempDirGuard,
        token: Option<&str>,
    ) -> (Arc<StandaloneBtControlPlane>, Arc<McpServer>, axum::Router) {
        build_test_harness_with_qbit(tmp, token, false, None, "").await
    }

    #[test]
    fn init_creates_0600_config_and_0700_dirs_and_respects_force() {
        let tmp = TempDirGuard::new("init");
        let target = tmp.path.join("workspace");
        cmd_init(&target, false, false, "").expect("init succeeds");

        let toml_path = target.join("monarr-bt.toml");
        assert!(toml_path.is_file());
        assert!(target.join("downloads").is_dir());
        assert!(target.join("bt-resume").is_dir());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let cfg_mode = std::fs::metadata(&toml_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(cfg_mode, 0o600, "monarr-bt.toml must be 0600");
            for dir in [
                &target,
                &target.join("downloads"),
                &target.join("bt-resume"),
            ] {
                let dmode = std::fs::metadata(dir).unwrap().permissions().mode() & 0o777;
                assert_eq!(dmode, 0o700, "dir {} must be 0700", dir.display());
            }
        }

        let loaded = StandaloneBtConfig::load(&toml_path).expect("generated config loads");
        assert!(!loaded.qbit.enabled);
        let tok_len = loaded
            .mcp
            .auth_token
            .as_ref()
            .map(|s| s.expose_secret().len())
            .unwrap_or(0);
        assert_eq!(tok_len, 64, "32-byte random hex token must be 64 hex chars");

        assert!(
            cmd_init(&target, false, false, "").is_err(),
            "must refuse overwrite without --force"
        );
        assert!(
            cmd_init(&target, true, true, "/qbit/").is_ok(),
            "must overwrite with --force and --qbit"
        );
        let qbit_loaded = StandaloneBtConfig::load(&toml_path).expect("qbit config loads");
        assert!(qbit_loaded.qbit.enabled);
        assert_eq!(qbit_loaded.qbit.url_base, "/qbit");
        assert!(qbit_loaded.effective_qbit_password().is_some());
    }

    #[tokio::test]
    async fn control_plane_enforces_private_only_blocked_trackers_and_path_containment() {
        let tmp = TempDirGuard::new("policy");
        let (control, _mcp, _router) =
            build_test_harness(&tmp, Some("test-token-0123456789")).await;
        control
            .patch_config(json!({
                "daemon": {
                    "blocked_trackers": ["evil.tracker"]
                }
            }))
            .await
            .expect("adding blocked_trackers succeeds");

        // 1. Rejects magnet link when require_private_torrents = true.
        let mag_err = control
            .add_transfer(AddTransferRequest {
                source: TransferSource::Magnet(
                    "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567".into(),
                ),
                save_path: None,
                category: None,
                tags: vec![],
                paused: true,
                skip_hash_check: false,
                preferred_backend: None,
                tracker_hint: None,
                auto_tmm: None,
                content_layout: None,
                preferred_backend_name: None,
                initial_file_priorities: None,
                ratio_limit: None,
                seeding_time_limit_mins: None,
            })
            .await
            .unwrap_err();
        assert!(matches!(mag_err, MonarrError::Policy(_)));

        // 2. Rejects private=0 .torrent.
        let pub_bytes = sample_torrent_bytes("public-iso", "https://good.tracker/announce", false);
        let pub_err = control
            .add_transfer(AddTransferRequest {
                source: TransferSource::TorrentBytes(pub_bytes),
                save_path: None,
                category: None,
                tags: vec![],
                paused: true,
                skip_hash_check: false,
                preferred_backend: None,
                tracker_hint: None,
                auto_tmm: None,
                content_layout: None,
                preferred_backend_name: None,
                initial_file_priorities: None,
                ratio_limit: None,
                seeding_time_limit_mins: None,
            })
            .await
            .unwrap_err();
        assert!(matches!(pub_err, MonarrError::Policy(_)));

        // 3. Rejects blocked_trackers (subdomain + trailing dot).
        let blk_bytes = sample_torrent_bytes(
            "blocked-rel",
            "https://sub.evil.tracker./announce?passkey=abc123",
            true,
        );
        let blk_err = control
            .add_transfer(AddTransferRequest {
                source: TransferSource::TorrentBytes(blk_bytes),
                save_path: None,
                category: None,
                tags: vec![],
                paused: true,
                skip_hash_check: false,
                preferred_backend: None,
                tracker_hint: None,
                auto_tmm: None,
                content_layout: None,
                preferred_backend_name: None,
                initial_file_priorities: None,
                ratio_limit: None,
                seeding_time_limit_mins: None,
            })
            .await
            .unwrap_err();
        assert!(matches!(blk_err, MonarrError::Policy(_)));

        // 4. Rejects add_transfer with save_path outside download_roots.
        let priv_bytes = sample_torrent_bytes("priv-rel", "https://good.tracker/announce", true);
        let outside_dir = tmp.path.join("outside");
        std::fs::create_dir_all(&outside_dir).unwrap();
        let out_err = control
            .add_transfer(AddTransferRequest {
                source: TransferSource::TorrentBytes(priv_bytes.clone()),
                save_path: Some(outside_dir.clone()),
                category: None,
                tags: vec![],
                paused: true,
                skip_hash_check: false,
                preferred_backend: None,
                tracker_hint: None,
                auto_tmm: None,
                content_layout: None,
                preferred_backend_name: None,
                initial_file_priorities: None,
                ratio_limit: None,
                seeding_time_limit_mins: None,
            })
            .await
            .unwrap_err();
        assert!(matches!(out_err, MonarrError::Policy(_)));

        // 5. Accepts valid private=1 .torrent, rejects outside-root & .. & symlink set_transfer_location.
        let added = control
            .add_transfer(AddTransferRequest {
                source: TransferSource::TorrentBytes(priv_bytes),
                save_path: None,
                category: Some("tv".into()),
                tags: vec!["test".into()],
                paused: true,
                skip_hash_check: false,
                preferred_backend: None,
                tracker_hint: None,
                auto_tmm: None,
                content_layout: None,
                preferred_backend_name: None,
                initial_file_priorities: None,
                ratio_limit: None,
                seeding_time_limit_mins: None,
            })
            .await
            .expect("private=1 torrent adds cleanly");

        let loc_err = control
            .set_transfer_location(&added.info_hash, &outside_dir.display().to_string())
            .await
            .unwrap_err();
        assert!(matches!(loc_err, MonarrError::Policy(_)));

        let trav_err = control
            .set_transfer_location(&added.info_hash, "../outside")
            .await
            .unwrap_err();
        assert!(matches!(trav_err, MonarrError::Policy(_)));

        #[cfg(unix)]
        {
            let dl_root = tmp.path.join("downloads");
            let escape_link = dl_root.join("escape_link");
            std::os::unix::fs::symlink(&outside_dir, &escape_link).unwrap();
            let sym_err = control
                .set_transfer_location(&added.info_hash, &escape_link.display().to_string())
                .await
                .unwrap_err();
            assert!(matches!(sym_err, MonarrError::Policy(_)));
        }

        // Valid subdirectory inside download_roots succeeds.
        let valid_sub = tmp.path.join("downloads").join("season1");
        let ok_loc = control
            .set_transfer_location(&added.info_hash, &valid_sub.display().to_string())
            .await
            .expect("relocation inside download_roots succeeds");
        assert_eq!(ok_loc["ok"], true);

        // 6. Rejects weakening security policy via patch_config.
        assert!(control
            .patch_config(json!({ "daemon": { "require_private_torrents": false } }))
            .await
            .is_err());
        assert!(control
            .patch_config(json!({ "bt": { "require_private_torrents": false } }))
            .await
            .is_err());
        assert!(control
            .patch_config(json!({ "daemon": { "blocked_trackers": [] } }))
            .await
            .is_err());
        assert!(control
            .patch_config(json!({ "bt": { "blocked_trackers": [] } }))
            .await
            .is_err());
        assert!(control
            .patch_config(json!({ "bt": { "use_default_strict_whitelist": false } }))
            .await
            .is_err());
        assert!(control
            .patch_config(json!({ "bt": { "user_agent": "Monarr/0.9.9" } }))
            .await
            .is_err());
        assert!(control
            .patch_config(json!({ "bt": { "peer_id_prefix": "-MN0999-" } }))
            .await
            .is_err());
        assert!(control
            .patch_config(json!({ "mcp": { "require_explicit_confirm_for_destructive": false } }))
            .await
            .is_err());
        assert!(control
            .patch_config(json!({ "bt": { "approved_private_trackers": ["broadcasthe.net"] } }))
            .await
            .is_err());

        // 7. Module gating: only BtNative & Mcp compiled.
        let mods = control.list_modules().await;
        assert_eq!(mods.len(), 2);
        assert!(control
            .require_module_enabled(ModuleId::MediaTv)
            .await
            .is_err());
        assert!(control
            .require_any_module_enabled(&[ModuleId::MediaTv, ModuleId::BtNative])
            .await
            .is_ok());

        control
            .control_transfer(
                &added.info_hash,
                TransferAction::Remove,
                DeletePolicy::TorrentOnly,
            )
            .await
            .expect("remove torrent cleanly");
    }

    #[tokio::test]
    async fn http_mcp_enforces_auth_headers_and_exposes_only_core_bt_transfers_tools() {
        let tmp = TempDirGuard::new("http");
        let token = "supersecretbearertoken0123456789";
        let (_control, _mcp, router) = build_test_harness(&tmp, Some(token)).await;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });

        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        // 1. /healthz works unauthenticated and sets security headers.
        let hz = client
            .get(format!("{base_url}/healthz"))
            .send()
            .await
            .unwrap();
        assert_eq!(hz.status(), reqwest::StatusCode::OK);
        assert_eq!(
            hz.headers().get(reqwest::header::CACHE_CONTROL).unwrap(),
            "private, no-store"
        );
        assert_eq!(
            hz.headers()
                .get(reqwest::header::X_CONTENT_TYPE_OPTIONS)
                .unwrap(),
            "nosniff"
        );
        assert_eq!(
            hz.headers().get(reqwest::header::X_FRAME_OPTIONS).unwrap(),
            "DENY"
        );
        assert_eq!(
            hz.headers().get("cross-origin-resource-policy").unwrap(),
            "same-origin"
        );
        let hz_json: Value = hz.json().await.unwrap();
        assert_eq!(hz_json["status"], "ok");
        assert_eq!(hz_json["service"], "monarr-bt");
        assert_eq!(hz_json["public_discovery_compiled"], false);

        // 2. Auth-gated routes reject missing or invalid Bearer tokens with 401.
        for (method, path) in [
            ("POST", "/mcp"),
            ("GET", "/metrics"),
            ("GET", "/api/v1/status"),
            ("GET", "/api/v1/doctor"),
        ] {
            let url = format!("{base_url}{path}");
            let unauth = if method == "POST" {
                client
                    .post(&url)
                    .header(reqwest::header::CONTENT_TYPE, "application/json")
                    .body(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#)
                    .send()
                    .await
                    .unwrap()
            } else {
                client.get(&url).send().await.unwrap()
            };
            assert_eq!(
                unauth.status(),
                reqwest::StatusCode::UNAUTHORIZED,
                "{method} {path}"
            );

            let wrong = if method == "POST" {
                client
                    .post(&url)
                    .bearer_auth("wrong-token")
                    .header(reqwest::header::CONTENT_TYPE, "application/json")
                    .body(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#)
                    .send()
                    .await
                    .unwrap()
            } else {
                client
                    .get(&url)
                    .bearer_auth("wrong-token")
                    .send()
                    .await
                    .unwrap()
            };
            assert_eq!(
                wrong.status(),
                reqwest::StatusCode::UNAUTHORIZED,
                "{method} {path}"
            );
        }

        // 3. Authenticated /mcp initialize + tools/list exposes ONLY core + bt + transfers tools.
        let init_resp = client
            .post(format!("{base_url}/mcp"))
            .bearer_auth(token)
            .json(&json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize" }))
            .send()
            .await
            .unwrap();
        assert_eq!(init_resp.status(), reqwest::StatusCode::OK);

        let list_json: Value = client
            .post(format!("{base_url}/mcp"))
            .bearer_auth(token)
            .json(&json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let tools = list_json["result"]["tools"].as_array().unwrap();
        let names: Vec<&str> = tools
            .iter()
            .filter_map(|t| t.get("name").and_then(Value::as_str))
            .collect();

        assert!(names.contains(&"monarr_status"));
        assert!(names.contains(&"monarr_bt_telemetry"));
        assert!(names.contains(&"monarr_bt_diagnose"));
        assert!(names.contains(&"monarr_transfer_add"));
        assert!(names.contains(&"monarr_transfers_list"));
        assert!(names.contains(&"monarr_transfer_control"));

        for forbidden in [
            "monarr_library_list",
            "monarr_plex_status",
            "monarr_livetv_status",
            "monarr_horizon_status",
            "monarr_email_status",
            "monarr_youtube_status",
            "monarr_guardian_audit",
            "monarr_search",
        ] {
            assert!(
                !names.contains(&forbidden),
                "non-BT tool '{forbidden}' leaked into tools/list"
            );
        }

        // 4. End-to-end MCP tool flow over HTTP: telemetry -> private=0 reject -> private=1 add -> list -> diagnose -> 2-phase remove.
        let telem_json: Value = client
            .post(format!("{base_url}/mcp"))
            .bearer_auth(token)
            .json(&json!({
                "jsonrpc": "2.0", "id": 3, "method": "tools/call",
                "params": { "name": "monarr_bt_telemetry", "arguments": {} }
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(telem_json["result"]["isError"], false);

        let pub_b64 = base64::engine::general_purpose::STANDARD.encode(sample_torrent_bytes(
            "public-iso",
            "https://good.tracker/announce",
            false,
        ));
        let reject_json: Value = client
            .post(format!("{base_url}/mcp"))
            .bearer_auth(token)
            .json(&json!({
                "jsonrpc": "2.0", "id": 4, "method": "tools/call",
                "params": { "name": "monarr_transfer_add", "arguments": { "torrent_base64": pub_b64, "paused": true } }
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(reject_json["result"]["isError"], true);
        assert_eq!(
            reject_json["result"]["structuredContent"]["code"],
            "POLICY_BLOCKED"
        );

        let priv_b64 = base64::engine::general_purpose::STANDARD.encode(sample_torrent_bytes(
            "private-release",
            "https://good.tracker/announce",
            true,
        ));
        let add_json: Value = client
            .post(format!("{base_url}/mcp"))
            .bearer_auth(token)
            .json(&json!({
                "jsonrpc": "2.0", "id": 5, "method": "tools/call",
                "params": { "name": "monarr_transfer_add", "arguments": { "torrent_base64": priv_b64, "paused": true } }
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(add_json["result"]["isError"], false);
        let added_hash = add_json["result"]["structuredContent"]["info_hash"]
            .as_str()
            .unwrap()
            .to_string();

        let listed_json: Value = client
            .post(format!("{base_url}/mcp"))
            .bearer_auth(token)
            .json(&json!({
                "jsonrpc": "2.0", "id": 6, "method": "tools/call",
                "params": { "name": "monarr_transfers_list", "arguments": {} }
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(listed_json["result"]["structuredContent"]["total"], 1);

        let diag_json: Value = client
            .post(format!("{base_url}/mcp"))
            .bearer_auth(token)
            .json(&json!({
                "jsonrpc": "2.0", "id": 7, "method": "tools/call",
                "params": { "name": "monarr_bt_diagnose", "arguments": {} }
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(diag_json["result"]["isError"], false);

        // Two-phase remove
        let prev_json: Value = client
            .post(format!("{base_url}/mcp"))
            .bearer_auth(token)
            .json(&json!({
                "jsonrpc": "2.0", "id": 8, "method": "tools/call",
                "params": {
                    "name": "monarr_transfer_control",
                    "arguments": { "info_hash": added_hash, "action": "remove", "delete_policy": "torrent_only" }
                }
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let confirm_tok = prev_json["result"]["structuredContent"]["confirm_token"]
            .as_str()
            .unwrap()
            .to_string();
        let rm_json: Value = client
            .post(format!("{base_url}/mcp"))
            .bearer_auth(token)
            .json(&json!({
                "jsonrpc": "2.0", "id": 9, "method": "tools/call",
                "params": {
                    "name": "monarr_transfer_control",
                    "arguments": {
                        "info_hash": added_hash,
                        "action": "remove",
                        "delete_policy": "torrent_only",
                        "confirm_token": confirm_tok
                    }
                }
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(rm_json["result"]["isError"], false);

        // 5. Test stdio-to-HTTP MCP bridge helper against live listener.
        let bridge_input = format!(
            "{}\n{}\n",
            json!({ "jsonrpc": "2.0", "id": 10, "method": "initialize" }),
            json!({ "jsonrpc": "2.0", "id": 11, "method": "ping" }),
        );
        let mut bridge_out: Vec<u8> = Vec::new();
        bridge_stdio_to_http_mcp(
            BufReader::new(bridge_input.as_bytes()),
            &mut bridge_out,
            &format!("{base_url}/mcp"),
            Some(token),
            &client,
        )
        .await
        .expect("stdio bridge succeeds");
        let bridge_lines: Vec<&str> = std::str::from_utf8(&bridge_out).unwrap().lines().collect();
        assert_eq!(bridge_lines.len(), 2);

        // 6. Authenticated /metrics, /api/v1/status, and /api/v1/doctor succeed.
        let doc_json = get_authed_json(&format!("{base_url}/api/v1/doctor"), Some(token))
            .await
            .unwrap();
        assert_eq!(doc_json["ok"], true);

        let st_json = get_authed_json(&format!("{base_url}/api/v1/status"), Some(token))
            .await
            .unwrap();
        assert_eq!(st_json["service"], "monarr-bt");

        let m_text = client
            .get(format!("{base_url}/metrics"))
            .bearer_auth(token)
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(m_text.contains("monarr_bt_public_discovery_compiled 0"));
        assert!(!m_text.contains(token));

        // 7. When [qbit].enabled = false, qBit endpoints return 404 and doctor/status reflect disabled state.
        let qbit_404 = client
            .get(format!("{base_url}/api/v2/app/version"))
            .send()
            .await
            .unwrap();
        assert_eq!(qbit_404.status(), reqwest::StatusCode::NOT_FOUND);
        assert_eq!(st_json["qbit_compat"]["enabled"], false);
        assert!(doc_json["checks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["name"] == "qbit_compat_boundary" && c["status"] == "ok"));

        server_task.abort();
    }

    fn sample_large_torrent_bytes(name: &str, announce: &str, piece_count: usize) -> Vec<u8> {
        let mut info = BTreeMap::new();
        info.insert(
            b"name".to_vec(),
            BencodeValue::Bytes(name.as_bytes().to_vec()),
        );
        info.insert(
            b"length".to_vec(),
            BencodeValue::Int((piece_count as i64) * 16384),
        );
        info.insert(b"piece length".to_vec(), BencodeValue::Int(16384));
        info.insert(
            b"pieces".to_vec(),
            BencodeValue::Bytes(vec![0x5A; piece_count * 20]),
        );
        info.insert(b"private".to_vec(), BencodeValue::Int(1));

        let mut root = BTreeMap::new();
        root.insert(
            b"announce".to_vec(),
            BencodeValue::Bytes(announce.as_bytes().to_vec()),
        );
        root.insert(b"info".to_vec(), BencodeValue::Dict(info));
        BencodeValue::Dict(root).encode()
    }

    #[tokio::test]
    async fn qbit_standalone_auth_isolation_lockout_csrf_and_url_base() {
        let tmp = TempDirGuard::new("qbit-auth");
        let mcp_token = "mcp-only-bearer-token-0123456789";
        let qbit_pass = "qbit-only-secret-token-987654321";
        let (control, _mcp, router) =
            build_test_harness_with_qbit(&tmp, Some(mcp_token), true, Some(qbit_pass), "/qbit")
                .await;

        // Runtime config patch must reject mutating qBit boundary settings.
        for patch in [
            json!({ "qbit": { "enabled": false } }),
            json!({ "qbit": { "username": "other" } }),
            json!({ "qbit": { "password": "new-password-012345" } }),
            json!({ "qbit": { "url_base": "/other" } }),
        ] {
            assert!(
                control.patch_config(patch.clone()).await.is_err(),
                "patch_config must reject {patch}"
            );
        }

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                router.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await;
        });

        let client = reqwest::Client::builder()
            .no_proxy()
            .cookie_store(true)
            .build()
            .unwrap();

        // 1. [mcp].auth_token must NOT authenticate qBit API; [qbit].password must NOT authenticate MCP/v1.
        let wrong_login = client
            .post(format!("{base_url}/qbit/api/v2/auth/login"))
            .form(&[("username", "admin"), ("password", mcp_token)])
            .send()
            .await
            .unwrap();
        assert_eq!(wrong_login.status(), reqwest::StatusCode::OK);
        assert!(wrong_login
            .headers()
            .get(reqwest::header::SET_COOKIE)
            .is_none());
        assert_eq!(wrong_login.text().await.unwrap(), "Fails.");

        let mcp_bearer_on_qbit = client
            .get(format!("{base_url}/qbit/api/v2/app/version"))
            .bearer_auth(mcp_token)
            .send()
            .await
            .unwrap();
        assert_eq!(mcp_bearer_on_qbit.status(), reqwest::StatusCode::FORBIDDEN);

        let qbit_bearer_on_status = client
            .get(format!("{base_url}/api/v1/status"))
            .bearer_auth(qbit_pass)
            .send()
            .await
            .unwrap();
        assert_eq!(
            qbit_bearer_on_status.status(),
            reqwest::StatusCode::UNAUTHORIZED
        );

        // 2. Cross-origin POST /qbit/api/v2/auth/login blocked with 403 CSRF even without SID.
        let csrf_login = client
            .post(format!("{base_url}/qbit/api/v2/auth/login"))
            .header(reqwest::header::ORIGIN, "http://evil.example")
            .form(&[("username", "admin"), ("password", qbit_pass)])
            .send()
            .await
            .unwrap();
        assert_eq!(csrf_login.status(), reqwest::StatusCode::FORBIDDEN);

        // 3. Valid login sets SID cookie; status reflects active_sessions = 1 & qbit.password source.
        let ok_login = client
            .post(format!("{base_url}/qbit/api/v2/auth/login"))
            .form(&[("username", "admin"), ("password", qbit_pass)])
            .send()
            .await
            .unwrap();
        assert_eq!(ok_login.status(), reqwest::StatusCode::OK);
        assert_eq!(ok_login.text().await.unwrap(), "Ok.");

        let ver = client
            .get(format!("{base_url}/qbit/api/v2/app/version"))
            .send()
            .await
            .unwrap();
        assert_eq!(ver.status(), reqwest::StatusCode::OK);
        assert_eq!(ver.text().await.unwrap(), "v5.0.0");

        let st_json = get_authed_json(&format!("{base_url}/api/v1/status"), Some(mcp_token))
            .await
            .unwrap();
        assert_eq!(st_json["qbit_compat"]["enabled"], true);
        assert_eq!(st_json["qbit_compat"]["url_base"], "/qbit");
        assert_eq!(st_json["qbit_compat"]["password_source"], "qbit.password");
        assert_eq!(st_json["qbit_compat"]["active_sessions"], 1);

        let doc_json = get_authed_json(&format!("{base_url}/api/v1/doctor"), Some(mcp_token))
            .await
            .unwrap();
        assert_eq!(doc_json["ok"], true);
        assert!(doc_json["checks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["name"] == "qbit_compat_boundary" && c["status"] == "ok"));

        // 4. Cross-origin CSRF on cookie-authenticated POST is rejected with 403.
        let csrf_post = client
            .post(format!("{base_url}/qbit/api/v2/torrents/pause"))
            .header(reqwest::header::ORIGIN, "http://127.0.0.1:9999")
            .form(&[("hashes", "all")])
            .send()
            .await
            .unwrap();
        assert_eq!(csrf_post.status(), reqwest::StatusCode::FORBIDDEN);

        // 5. 5 failed logins from a client IP lock out the 6th attempt with 429 + Retry-After.
        let raw_client = reqwest::Client::builder().no_proxy().build().unwrap();
        for _ in 0..5 {
            let r = raw_client
                .post(format!("{base_url}/qbit/api/v2/auth/login"))
                .header("x-forwarded-for", "198.51.100.77")
                .form(&[("username", "admin"), ("password", "wrong-pw")])
                .send()
                .await
                .unwrap();
            assert_eq!(r.status(), reqwest::StatusCode::OK);
        }
        let locked = raw_client
            .post(format!("{base_url}/qbit/api/v2/auth/login"))
            .header("x-forwarded-for", "198.51.100.77")
            .form(&[("username", "admin"), ("password", qbit_pass)])
            .send()
            .await
            .unwrap();
        assert_eq!(locked.status(), reqwest::StatusCode::TOO_MANY_REQUESTS);
        assert!(locked.headers().get(reqwest::header::RETRY_AFTER).is_some());

        server_task.abort();
    }

    #[tokio::test]
    async fn qbit_standalone_enforces_private_ssrf_savepath_large_torrent_hardlink_and_maindata() {
        let tmp = TempDirGuard::new("qbit-policy");
        let token = "qbit-test-token-0123456789abcdef";
        let (control, _mcp, router) =
            build_test_harness_with_qbit(&tmp, Some(token), true, None, "").await;
        control
            .patch_config(json!({
                "daemon": {
                    "blocked_trackers": ["evil.tracker"]
                }
            }))
            .await
            .expect("add blocked_trackers");

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                router.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await;
        });

        let client = reqwest::Client::builder()
            .no_proxy()
            .cookie_store(true)
            .build()
            .unwrap();

        let login = client
            .post(format!("{base_url}/api/v2/auth/login"))
            .form(&[("username", "admin"), ("password", token)])
            .send()
            .await
            .unwrap();
        assert_eq!(login.status(), reqwest::StatusCode::OK);

        // 1. Rejects magnet:, SSRF, BTN, and blocked_trackers URLs.
        for blocked_url in [
            "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567",
            "http://169.254.169.254/latest/meta-data/",
            "http://127.0.0.1:9999/secret.torrent",
            "https://broadcasthe.net/torrents.php?action=download&id=1",
            "https://sub.evil.tracker/torrents.php?id=9&passkey=sekret",
        ] {
            let res = client
                .post(format!("{base_url}/api/v2/torrents/add"))
                .form(&[("urls", blocked_url)])
                .send()
                .await
                .unwrap();
            assert_eq!(
                res.status(),
                reqwest::StatusCode::FORBIDDEN,
                "must reject URL {blocked_url}"
            );
            let txt = res.text().await.unwrap();
            assert!(!txt.contains("sekret"), "passkey leaked in {txt}");
        }

        // 2. Rejects private=0 and blocked_trackers .torrent multipart uploads.
        async fn post_multipart(
            client: &reqwest::Client,
            base_url: &str,
            bytes: Vec<u8>,
            extra: &[(&str, &str)],
        ) -> reqwest::Response {
            let boundary = "----monarrQbitTestBoundary";
            let mut body = Vec::new();
            for (k, v) in extra {
                body.extend_from_slice(
                    format!(
                        "--{boundary}\r\nContent-Disposition: form-data; name=\"{k}\"\r\n\r\n{v}\r\n"
                    )
                    .as_bytes(),
                );
            }
            body.extend_from_slice(
                format!(
                    "--{boundary}\r\nContent-Disposition: form-data; name=\"torrents\"; filename=\"test.torrent\"\r\nContent-Type: application/x-bittorrent\r\n\r\n"
                )
                .as_bytes(),
            );
            body.extend_from_slice(&bytes);
            body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
            client
                .post(format!("{base_url}/api/v2/torrents/add"))
                .header(
                    reqwest::header::CONTENT_TYPE,
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .body(body)
                .send()
                .await
                .unwrap()
        }

        let pub_bytes = sample_torrent_bytes("pub-iso", "https://good.tracker/announce", false);
        assert_eq!(
            post_multipart(&client, &base_url, pub_bytes, &[("paused", "true")])
                .await
                .status(),
            reqwest::StatusCode::FORBIDDEN
        );

        let blk_bytes = sample_torrent_bytes(
            "blk-rel",
            "https://sub.evil.tracker/announce?passkey=tok999",
            true,
        );
        let blk_resp = post_multipart(&client, &base_url, blk_bytes, &[("paused", "true")]).await;
        assert_eq!(blk_resp.status(), reqwest::StatusCode::FORBIDDEN);
        assert!(!blk_resp.text().await.unwrap().contains("tok999"));

        // 3. Rejects outside-root savepath and broken symlinks.
        let priv_bytes = sample_torrent_bytes("priv-rel", "https://good.tracker/announce", true);
        let outside = tmp.path.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        assert_eq!(
            post_multipart(
                &client,
                &base_url,
                priv_bytes.clone(),
                &[("paused", "true"), ("savepath", outside.to_str().unwrap())],
            )
            .await
            .status(),
            reqwest::StatusCode::BAD_REQUEST
        );

        #[cfg(unix)]
        {
            let broken = tmp.path.join("downloads").join("broken_escape");
            std::os::unix::fs::symlink(outside.join("missing"), &broken).unwrap();
            assert_eq!(
                post_multipart(
                    &client,
                    &base_url,
                    priv_bytes,
                    &[("paused", "true"), ("savepath", broken.to_str().unwrap())],
                )
                .await
                .status(),
                reqwest::StatusCode::BAD_REQUEST
            );
        }

        // 4. Accepts >2 MiB private=1 .torrent while /mcp rejects payloads exceeding MAX_MCP_MESSAGE_BYTES (413).
        let large_bytes = sample_large_torrent_bytes(
            "Large.Private.Release",
            "https://good.tracker/ann",
            125_000,
        );
        assert!(large_bytes.len() > 2 * 1024 * 1024);
        let large_res =
            post_multipart(&client, &base_url, large_bytes, &[("paused", "true")]).await;
        assert_eq!(large_res.status(), reqwest::StatusCode::OK);

        let oversized_mcp = vec![b' '; MAX_MCP_MESSAGE_BYTES + 1024];
        let mcp_413 = client
            .post(format!("{base_url}/mcp"))
            .bearer_auth(token)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(oversized_mcp)
            .send()
            .await
            .unwrap();
        assert_eq!(mcp_413.status(), reqwest::StatusCode::PAYLOAD_TOO_LARGE);

        // 5. setPreferences {"dht": true} -> 403 Forbidden.
        let dht_res = client
            .post(format!("{base_url}/api/v2/app/setPreferences"))
            .body(r#"{"dht":true}"#)
            .send()
            .await
            .unwrap();
        assert_eq!(dht_res.status(), reqwest::StatusCode::FORBIDDEN);

        // 6. sync/maindata rid=0 -> rid=1 delta sync.
        let md0: Value = client
            .get(format!("{base_url}/api/v2/sync/maindata?rid=0"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(md0["full_update"], true);
        let rid1 = md0["rid"].as_u64().unwrap();
        assert_eq!(rid1, 1);
        let torrents_map = md0["torrents"].as_object().unwrap();
        assert_eq!(torrents_map.len(), 1);
        let added_hash = torrents_map.keys().next().unwrap().clone();

        let md1: Value = client
            .get(format!("{base_url}/api/v2/sync/maindata?rid={rid1}"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(md1["full_update"], false);
        assert_eq!(md1["rid"], 2);

        // 7. deleteFiles=true maps strictly to SafeHardlink, preserving hardlinked library files.
        let dl_file = tmp.path.join("downloads").join("Large.Private.Release");
        std::fs::write(&dl_file, b"golden-media-bytes").unwrap();
        let lib_file = tmp.path.join("library_hardlink.bin");
        std::fs::hard_link(&dl_file, &lib_file).unwrap();

        let del_res = client
            .post(format!("{base_url}/api/v2/torrents/delete"))
            .form(&[("hashes", added_hash.as_str()), ("deleteFiles", "true")])
            .send()
            .await
            .unwrap();
        assert_eq!(del_res.status(), reqwest::StatusCode::OK);
        assert_eq!(
            std::fs::read(&lib_file).expect("hardlink sibling must survive deleteFiles=true"),
            b"golden-media-bytes"
        );

        server_task.abort();
    }

    #[tokio::test]
    async fn boot_preserves_download_dir_permissions_and_cli_qbit_override_fails_closed() {
        let tmp = TempDirGuard::new("boot-perms");
        let data_dir = tmp.path.join("data");
        let dl_dir = tmp.path.join("shared_downloads");
        let resume_dir = data_dir.join("bt-resume");
        std::fs::create_dir_all(&dl_dir).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&dl_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let cfg_path = tmp.path.join("monarr-bt.toml");
        let toml_raw = format!(
            r#"
[daemon]
data_dir = "{}"
download_roots = ["{}"]

[bt]
listen_addr = "127.0.0.1:0"
download_dir = "{}"
resume_dir = "{}"
"#,
            data_dir.display(),
            dl_dir.display(),
            dl_dir.display(),
            resume_dir.display(),
        );
        std::fs::write(&cfg_path, toml_raw).unwrap();

        // --qbit CLI override must fail closed when no password or mcp.auth_token is configured.
        let fail_closed = boot_standalone_bundle(&cfg_path, Some(true)).await;
        assert!(fail_closed.is_err());

        // Normal boot keeps existing download_dir 0755 permissions intact while securing data_dir/resume_dir 0700.
        let bundle = boot_standalone_bundle(&cfg_path, None)
            .await
            .expect("boot succeeds");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dl_mode = std::fs::metadata(&dl_dir).unwrap().permissions().mode() & 0o777;
            assert_eq!(
                dl_mode, 0o755,
                "download_dir mode must not be forced to 0700"
            );
            let data_mode = std::fs::metadata(&data_dir).unwrap().permissions().mode() & 0o777;
            assert_eq!(data_mode, 0o700);
            let res_mode = std::fs::metadata(&resume_dir).unwrap().permissions().mode() & 0o777;
            assert_eq!(res_mode, 0o700);
        }
        shutdown_standalone_bundle(&bundle).await;
    }

    #[tokio::test]
    async fn control_plane_hardens_runtime_patch_live_mcp_peer_bans_and_auto_tmm_categories() {
        let tmp = TempDirGuard::new("ctrl-hardening");
        let (control, mcp, _router) =
            build_test_harness(&tmp, Some("secret-mcp-token-0123456789")).await;
        {
            let mut g = control.config.write().await;
            g.bt.proxy_url = Some("socks5h://alice:s3cr3t@127.0.0.1:1080".to_string());
            g.bt.bind_interface = Some("wg0".to_string());
        }

        // 1. #2: Runtime patches modifying/clearing/probing locked security/boundary keys fail closed.
        let outside_dir = tmp.path.join("outside");
        std::fs::create_dir_all(&outside_dir).unwrap();
        for bad_patch in [
            json!({ "mcp": { "auth_token": "guess-probe-token" } }),
            json!({ "mcp": { "auth_token": "secret-mcp-token-0123456789" } }),
            json!({ "mcp": { "auth_token": null } }),
            json!({ "mcp": { "fence_untrusted_data": false } }),
            json!({ "mcp": { "http_path": "/other-mcp" } }),
            json!({ "daemon": { "download_roots": [outside_dir] } }),
            json!({ "daemon": { "http_bind": "0.0.0.0:8790" } }),
            json!({ "daemon": { "data_dir": outside_dir } }),
            json!({ "bt": { "resume_dir": outside_dir } }),
            json!({ "bt": { "listen_addr": "0.0.0.0:6999" } }),
            json!({ "bt": { "proxy_url": null } }),
            json!({ "bt": { "proxy_url": "socks5h://127.0.0.1:9050" } }),
            json!({ "bt": { "proxy_url": "socks5h://alice:s3cr3t@127.0.0.1:1080" } }),
            json!({ "bt": { "bind_interface": null } }),
            json!({ "bt": { "bind_interface": "eth0" } }),
            json!({ "bt": { "ssrf_mitigation": false } }),
            json!({ "bt": { "download_dir": outside_dir } }),
        ] {
            let err = control
                .patch_config(bad_patch.clone())
                .await
                .expect_err(&format!("patch must be rejected: {bad_patch}"));
            assert!(
                matches!(err, MonarrError::Policy(_)),
                "expected Policy error for {bad_patch}, got {err:?}"
            );
            assert!(
                err.to_string().contains("monarr-bt.toml"),
                "expected restart guidance in {err}"
            );
        }

        // Redacted auth_token round-trip works when patching an allowed setting, and bt.download_dir
        // inside download_roots succeeds + syncs to NativeBtEngine (New #17).
        let sub_dl = tmp.path.join("downloads").join("sub");
        std::fs::create_dir_all(&sub_dl).unwrap();
        control
            .patch_config(json!({
                "mcp": { "auth_token": "[REDACTED]", "read_only": true },
                "bt": { "download_dir": sub_dl, "max_peers_per_torrent": 77 },
                "daemon": { "blocked_trackers": ["dyn.blocked.example"] }
            }))
            .await
            .expect("allowed runtime patch succeeds");

        // 2. #16: live_mcp_config() reflects patched read_only=true immediately in McpServer!
        assert!(control.live_mcp_config().await.is_some_and(|c| c.read_only));
        let ro_res = mcp
            .handle_jsonrpc(json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {
                    "name": "monarr_transfer_limits",
                    "arguments": { "download_limit_bps": 1024 }
                }
            }))
            .await
            .unwrap();
        assert_eq!(ro_res["result"]["isError"], true);
        assert!(ro_res["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("read_only"));

        // 3. #17: ban_transfer_peers returns exact valid unique IP count, ignoring invalid strings.
        let ban_res = control
            .ban_transfer_peers(vec![
                "not-an-ip".to_string(),
                "2001:db8::1:6881".to_string(),
                "[2001:db8::1]:6881".to_string(),
                "198.51.100.2:51413".to_string(),
                "198.51.100.2:12345".to_string(),
            ])
            .await
            .unwrap();
        assert_eq!(ban_res["banned_count"], 2);

        // 4. New #17: dynamic blocked_trackers synced to bt engine rejects new torrent using dyn.blocked.example.
        let dyn_blk_torrent =
            sample_torrent_bytes("dyn-blk", "https://sub.dyn.blocked.example/announce", true);
        let blk_err = control
            .add_transfer(AddTransferRequest {
                source: TransferSource::TorrentBytes(dyn_blk_torrent),
                save_path: None,
                category: None,
                tags: vec![],
                paused: true,
                skip_hash_check: false,
                preferred_backend: None,
                tracker_hint: None,
                auto_tmm: None,
                content_layout: None,
                preferred_backend_name: None,
                initial_file_priorities: None,
                ratio_limit: None,
                seeding_time_limit_mins: None,
            })
            .await
            .unwrap_err();
        assert!(matches!(blk_err, MonarrError::Policy(_)));

        // 5. New #17: category.save_path outside download_roots is rejected when auto_tmm=true
        //    even if req.save_path is valid, AND during tune_transfer!
        monarr_bt::queue::BtOpsStore::upsert_category(
            &control.db,
            "evil_cat",
            &outside_dir.to_string_lossy(),
            None,
        )
        .await
        .unwrap();

        let priv_torrent = sample_torrent_bytes("tmm-test", "https://good.tracker/announce", true);
        let tmm_add_err = control
            .add_transfer(AddTransferRequest {
                source: TransferSource::TorrentBytes(priv_torrent.clone()),
                save_path: Some(sub_dl.clone()),
                category: Some("evil_cat".to_string()),
                tags: vec![],
                paused: true,
                skip_hash_check: false,
                preferred_backend: None,
                tracker_hint: None,
                auto_tmm: Some(true),
                content_layout: None,
                preferred_backend_name: None,
                initial_file_priorities: None,
                ratio_limit: None,
                seeding_time_limit_mins: None,
            })
            .await
            .unwrap_err();
        assert!(matches!(tmm_add_err, MonarrError::Policy(_)));

        let ok_added = control
            .add_transfer(AddTransferRequest {
                source: TransferSource::TorrentBytes(priv_torrent),
                save_path: None,
                category: None,
                tags: vec![],
                paused: true,
                skip_hash_check: false,
                preferred_backend: None,
                tracker_hint: None,
                auto_tmm: Some(true),
                content_layout: None,
                preferred_backend_name: None,
                initial_file_priorities: None,
                ratio_limit: None,
                seeding_time_limit_mins: None,
            })
            .await
            .unwrap();
        assert!(ok_added.save_path.starts_with(&sub_dl));

        let tune_err = control
            .tune_transfer(&ok_added.info_hash, json!({ "category": "evil_cat" }))
            .await
            .unwrap_err();
        assert!(matches!(tune_err, MonarrError::Policy(_)));
    }

    #[tokio::test]
    async fn qbit_live_password_rotation_and_guarded_remote_url_fetch_work_end_to_end() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let tmp = TempDirGuard::new("qbit-extra-a-new3");
        let pw1 = "initial-qbit-pass-0123456789";
        let pw2 = "rotated-qbit-pass-9876543210";

        // Start a SOCKS5h mock serving a valid private=1 .torrent on allowed.example
        // and a 302 redirect to dynamic.blocked.example on redirect.example.
        let socks_ln = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let socks_addr = socks_ln.local_addr().unwrap();
        let torrent_payload =
            sample_torrent_bytes("socks-remote-rel", "https://good.tracker/announce", true);
        let torrent_payload_c = torrent_payload.clone();
        let socks_task = tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = socks_ln.accept().await else {
                    break;
                };
                let body = torrent_payload_c.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 2];
                    if s.read_exact(&mut buf).await.is_err() {
                        return;
                    }
                    let mut methods = vec![0u8; buf[1] as usize];
                    let _ = s.read_exact(&mut methods).await;
                    let _ = s.write_all(&[0x05, 0x00]).await;

                    let mut hdr = [0u8; 4];
                    if s.read_exact(&mut hdr).await.is_err() {
                        return;
                    }
                    match hdr[3] {
                        0x03 => {
                            let mut l = [0u8; 1];
                            let _ = s.read_exact(&mut l).await;
                            let mut dom = vec![0u8; l[0] as usize];
                            let _ = s.read_exact(&mut dom).await;
                        }
                        0x01 => {
                            let mut ip = [0u8; 4];
                            let _ = s.read_exact(&mut ip).await;
                        }
                        _ => return,
                    }
                    let mut p = [0u8; 2];
                    let _ = s.read_exact(&mut p).await;
                    let _ = s
                        .write_all(&[0x05, 0x00, 0x00, 0x01, 10, 0, 0, 2, 0x00, 0x50])
                        .await;

                    let mut req_buf = vec![0u8; 4096];
                    let n = s.read(&mut req_buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&req_buf[..n]);
                    if req.contains("GET /redirect.torrent ") {
                        let resp = "HTTP/1.1 302 Found\r\nLocation: http://dynamic.blocked.example/evil.torrent\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                        let _ = s.write_all(resp.as_bytes()).await;
                    } else {
                        let hdr_str = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/x-bittorrent\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = s.write_all(hdr_str.as_bytes()).await;
                        let _ = s.write_all(&body).await;
                    }
                });
            }
        });

        let (control, _mcp, router) =
            build_test_harness_with_qbit(&tmp, Some("mcp-tok-0123456789"), true, Some(pw1), "")
                .await;
        {
            let mut g = control.config.write().await;
            g.bt.proxy_url = Some(format!("socks5h://{socks_addr}"));
            g.daemon
                .blocked_trackers
                .push("dynamic.blocked.example".to_string());
        }

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                router.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await;
        });

        let client = reqwest::Client::builder()
            .no_proxy()
            .cookie_store(true)
            .build()
            .unwrap();

        // 1. Extra A: login with pw1 -> SID works; rotate config.qbit.password to pw2 -> old SID rejected!
        let login1 = client
            .post(format!("{base_url}/api/v2/auth/login"))
            .form(&[("username", "admin"), ("password", pw1)])
            .send()
            .await
            .unwrap();
        assert_eq!(login1.text().await.unwrap(), "Ok.");

        let ver1 = client
            .get(format!("{base_url}/api/v2/app/version"))
            .send()
            .await
            .unwrap();
        assert_eq!(ver1.status(), reqwest::StatusCode::OK);

        {
            let mut g = control.config.write().await;
            g.qbit.password = Some(SecretString::new(pw2));
        }

        let stale_ver = client
            .get(format!("{base_url}/api/v2/app/version"))
            .send()
            .await
            .unwrap();
        assert_eq!(stale_ver.status(), reqwest::StatusCode::FORBIDDEN);

        let login2 = client
            .post(format!("{base_url}/api/v2/auth/login"))
            .form(&[("username", "admin"), ("password", pw2)])
            .send()
            .await
            .unwrap();
        assert_eq!(login2.text().await.unwrap(), "Ok.");

        // 2. New #3: remote .torrent URL fetched via proxy_url succeeds; redirect to blocked_trackers fails 403!
        let add_ok = client
            .post(format!("{base_url}/api/v2/torrents/add"))
            .form(&[
                ("urls", "http://allowed.public.example/ok.torrent"),
                ("paused", "true"),
            ])
            .send()
            .await
            .unwrap();
        assert_eq!(add_ok.status(), reqwest::StatusCode::OK);
        assert_eq!(control.list_transfers().await.unwrap().len(), 1);

        let add_redir_blocked = client
            .post(format!("{base_url}/api/v2/torrents/add"))
            .form(&[(
                "urls",
                "http://allowed.public.example/redirect.torrent?passkey=sekret99",
            )])
            .send()
            .await
            .unwrap();
        assert_eq!(add_redir_blocked.status(), reqwest::StatusCode::FORBIDDEN);
        let redir_txt = add_redir_blocked.text().await.unwrap();
        assert!(!redir_txt.contains("sekret99"));

        server_task.abort();
        socks_task.abort();
    }

    #[tokio::test]
    async fn http_host_origin_guard_and_doctor_disk_and_kill_switch_checks() {
        let tmp = TempDirGuard::new("http-host-doc");
        let token = "host-origin-doctor-token-0123456789";
        let (control, _mcp, router) = build_test_harness(&tmp, Some(token)).await;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });

        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        // 1. New #7: non-loopback Host header on loopback bind rejected with 403.
        for bad_host in [
            "evil.example:8790",
            "127.0.0.1.evil.com:8790",
            "192.168.1.5",
        ] {
            let resp = client
                .get(format!("{base_url}/healthz"))
                .header(reqwest::header::HOST, bad_host)
                .send()
                .await
                .unwrap();
            assert_eq!(
                resp.status(),
                reqwest::StatusCode::FORBIDDEN,
                "non-loopback Host '{bad_host}' must be rejected"
            );
        }

        // Mismatched Origin on /mcp, /api/v1/*, and /metrics returns 403 Forbidden.
        for (method, path) in [
            ("POST", "/mcp"),
            ("GET", "/api/v1/status"),
            ("GET", "/api/v1/doctor"),
            ("GET", "/metrics"),
        ] {
            for bad_origin in [
                "http://evil.example",
                "http://localhost:9999",
                "http://127.0.0.1:1",
                "null",
            ] {
                let req = if method == "POST" {
                    client
                        .post(format!("{base_url}{path}"))
                        .bearer_auth(token)
                        .header(reqwest::header::CONTENT_TYPE, "application/json")
                        .header(reqwest::header::ORIGIN, bad_origin)
                        .body(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#)
                } else {
                    client
                        .get(format!("{base_url}{path}"))
                        .bearer_auth(token)
                        .header(reqwest::header::ORIGIN, bad_origin)
                };
                let resp = req.send().await.unwrap();
                assert_eq!(
                    resp.status(),
                    reqwest::StatusCode::FORBIDDEN,
                    "{method} {path} with Origin={bad_origin} must be 403"
                );
            }
        }

        // Matching loopback Host + matching Origin succeeds!
        let matching_origin = format!("http://{addr}");
        let ok_status = client
            .get(format!("{base_url}/api/v1/status"))
            .bearer_auth(token)
            .header(reqwest::header::ORIGIN, &matching_origin)
            .send()
            .await
            .unwrap();
        assert_eq!(ok_status.status(), reqwest::StatusCode::OK);

        // 2. #5 & #18: doctor checks network_kill_switch and fails on missing download_dir.
        {
            let mut g = control.config.write().await;
            g.bt.proxy_url = Some("socks5h://alice:s3cr3t@127.0.0.1:1080".to_string());
        }
        let doc_ok = get_authed_json(&format!("{base_url}/api/v1/doctor"), Some(token))
            .await
            .unwrap();
        let ks_check = doc_ok["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == "network_kill_switch")
            .unwrap();
        assert_eq!(ks_check["status"], "ok");
        assert!(!ks_check.to_string().contains("s3cr3t"));

        // Missing/inaccessible download_dir makes disk_space = "error" and ok = false (#18)!
        std::fs::remove_dir_all(tmp.path.join("downloads")).unwrap();
        let doc_bad = get_authed_json(&format!("{base_url}/api/v1/doctor"), Some(token))
            .await
            .unwrap();
        assert_eq!(doc_bad["ok"], false);
        let disk_check = doc_bad["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == "disk_space")
            .unwrap();
        assert_eq!(disk_check["status"], "error");

        // Invalid proxy_url makes network_kill_switch = "error" without leaking credentials (#5).
        {
            let mut g = control.config.write().await;
            g.bt.proxy_url = Some("socks5h:alice:pw99@127.0.0.1:1080".to_string());
        }
        let doc_bad_proxy = get_authed_json(&format!("{base_url}/api/v1/doctor"), Some(token))
            .await
            .unwrap();
        let ks_err = doc_bad_proxy["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == "network_kill_switch")
            .unwrap();
        assert_eq!(ks_err["status"], "error");

        server_task.abort();
    }

    #[tokio::test]
    async fn bounded_drain_aborts_open_sockets_and_mcp_shutdown_drains_bundle() {
        use tokio::io::AsyncWriteExt;
        use tokio::net::TcpStream;

        let tmp = TempDirGuard::new("drain-shutdown");
        let token = "drain-test-token-0123456789abcdef";
        let (_control, _mcp, router) = build_test_harness(&tmp, Some(token)).await;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        // Hold an open keep-alive HTTP socket that never closes on its own.
        let mut lingering = TcpStream::connect(addr).await.unwrap();
        lingering
            .write_all(
                b"GET /healthz HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: keep-alive\r\n\r\n",
            )
            .await
            .unwrap();

        let notify = Arc::new(tokio::sync::Notify::new());
        let notify_wait = Arc::clone(&notify);
        let drain_task = tokio::spawn(async move {
            serve_http_with_bounded_drain(
                listener,
                router,
                async move {
                    notify_wait.notified().await;
                },
                Duration::from_millis(120),
            )
            .await
        });

        tokio::time::sleep(Duration::from_millis(30)).await;
        notify.notify_one();

        // #6: Bounded drain must finish well under 1s even with open keep-alive connection.
        let joined = tokio::time::timeout(Duration::from_secs(2), drain_task)
            .await
            .expect("bounded drain must not hang on open sockets")
            .unwrap();
        assert!(joined.is_ok());

        // #7: run_mcp_stdio_until_shutdown + shutdown_standalone_bundle cleanly stops & checkpoints WAL.
        let cfg_path = tmp.path.join("bundle.toml");
        let data_dir = tmp.path.join("mcp_data");
        let dl_dir = tmp.path.join("mcp_dl");
        let resume_dir = tmp.path.join("mcp_res");
        let toml_raw = format!(
            "[daemon]\ndata_dir = \"{}\"\ndownload_roots = [\"{}\"]\n\n[bt]\nlisten_addr = \"127.0.0.1:0\"\ndownload_dir = \"{}\"\nresume_dir = \"{}\"\n",
            data_dir.display(),
            dl_dir.display(),
            dl_dir.display(),
            resume_dir.display(),
        );
        std::fs::write(&cfg_path, toml_raw).unwrap();
        let bundle = boot_standalone_bundle(&cfg_path, None).await.unwrap();
        let mcp_res = run_mcp_stdio_until_shutdown(Arc::clone(&bundle.mcp), async {
            tokio::time::sleep(Duration::from_millis(20)).await;
        })
        .await;
        assert!(mcp_res.is_ok());
        shutdown_standalone_bundle(&bundle).await;
    }

    #[tokio::test]
    async fn cli_http_helpers_report_non_json_errors_and_add_large_torrent_over_1_5_mib() {
        use axum::response::IntoResponse;
        use axum::routing::{get, post};

        let tmp = TempDirGuard::new("cli-helpers");
        let token = "cli-helper-token-0123456789abcdef";

        // 1. New #20: get_authed_json & post_mcp_tool report clean HTTP status + body snippet on non-JSON 4xx/5xx.
        let mock_app = axum::Router::new()
            .route(
                "/plain-502",
                get(|| async {
                    (
                        axum::http::StatusCode::BAD_GATEWAY,
                        "upstream gateway timeout https://u:pass123@tracker.test",
                    )
                        .into_response()
                }),
            )
            .route(
                "/plain-403",
                post(|| async {
                    (
                        axum::http::StatusCode::FORBIDDEN,
                        "403 Forbidden from reverse proxy",
                    )
                        .into_response()
                }),
            );
        let mock_ln = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mock_addr = mock_ln.local_addr().unwrap();
        let mock_task = tokio::spawn(async move {
            let _ = axum::serve(mock_ln, mock_app).await;
        });

        let err_get = get_authed_json(&format!("http://{mock_addr}/plain-502"), Some(token))
            .await
            .unwrap_err();
        let msg_get = err_get.to_string();
        assert!(msg_get.contains("HTTP 502"), "got: {msg_get}");
        assert!(msg_get.contains("upstream gateway timeout"));
        assert!(!msg_get.contains("pass123"), "secret leaked: {msg_get}");

        let err_post = post_mcp_tool(
            &format!("http://{mock_addr}/plain-403"),
            Some(token),
            "monarr_status",
            json!({}),
        )
        .await
        .unwrap_err();
        let msg_post = err_post.to_string();
        assert!(msg_post.contains("HTTP 403"), "got: {msg_post}");
        assert!(msg_post.contains("403 Forbidden from reverse proxy"));
        mock_task.abort();

        // 2. New #20: >1.5 MiB .torrent file succeeds via cmd_add over live HTTP /mcp (24 MiB limit).
        let (control, _mcp, router) = build_test_harness(&tmp, Some(token)).await;
        let ln = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = ln.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(ln, router).await;
        });

        let big_torrent = sample_large_torrent_bytes(
            "Over.1.5MiB.Release",
            "https://good.tracker/announce",
            90_000, // 90,000 * 20 bytes = 1.8 MB pieces (~2.4 MB base64 > old 2 MiB limit)
        );
        assert!(big_torrent.len() > 1_500_000);
        let torrent_path = tmp.path.join("big.torrent");
        std::fs::write(&torrent_path, &big_torrent).unwrap();

        let cfg_path = tmp.path.join("client.toml");
        let tok_cfg = format!(
            "[daemon]\ndata_dir = \"{}\"\ndownload_roots = [\"{}\"]\n\n[bt]\nlisten_addr = \"127.0.0.1:0\"\ndownload_dir = \"{}\"\nresume_dir = \"{}\"\n\n[mcp]\nauth_token = \"{token}\"\n",
            tmp.path.join("data").display(),
            tmp.path.join("downloads").display(),
            tmp.path.join("downloads").display(),
            tmp.path.join("resume").display(),
        );
        std::fs::write(&cfg_path, tok_cfg).unwrap();

        cmd_add(
            &torrent_path,
            &cfg_path,
            Some(&format!("http://{addr}/mcp")),
            None,
            true,
        )
        .await
        .expect("adding >1.5 MiB .torrent over HTTP MCP must succeed with 24 MiB limit");
        assert_eq!(control.list_transfers().await.unwrap().len(), 1);
        srv.abort();
    }
}
