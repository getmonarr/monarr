#![forbid(unsafe_code)]

mod config;
mod control;
mod http;

#[cfg(target_env = "musl")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

use anyhow::{bail, Context, Result};
use base64::Engine as _;
use clap::{Parser, Subcommand};
use config::{render_annotated_example_toml, StandaloneBtConfig};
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
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

#[derive(Parser)]
#[command(
    name = "monarr-bt",
    version,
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
        Commands::Init { dir, force } => cmd_init(&dir, force),
        Commands::VerifyConfig { config } => cmd_verify_config(&config),
        Commands::Serve { config } => cmd_serve(&config).await,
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

fn cmd_init(dir: &Path, force: bool) -> Result<()> {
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
    let rendered = render_annotated_example_toml(&token, &abs_dir);
    // Self-verify generated TOML before writing to disk.
    StandaloneBtConfig::from_toml_str(&rendered).context("generated config failed validation")?;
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

async fn boot_standalone_bundle(config_path: &Path) -> Result<StandaloneEngineBundle> {
    let cfg = StandaloneBtConfig::load(config_path)?;
    ensure_dir_0700(&cfg.daemon.data_dir)?;
    ensure_dir_0700(&cfg.bt.download_dir)?;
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
        .shutdown_all(Duration::from_secs(10))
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

async fn cmd_serve(config_path: &Path) -> Result<()> {
    let cfg_peek = StandaloneBtConfig::load(config_path)?;
    init_tracing(&cfg_peek.daemon.log_format);

    let bundle = boot_standalone_bundle(config_path).await?;
    let http_addr = bundle.cfg.parse_http_bind()?;
    let state = HttpState::new(
        Arc::clone(&bundle.control),
        Arc::clone(&bundle.mcp),
        Some(config_path.to_path_buf()),
    );
    let router = build_router(state, &bundle.cfg.mcp.http_path);
    let listener = TcpListener::bind(http_addr)
        .await
        .with_context(|| format!("failed to bind HTTP listener on {http_addr}"))?;

    info!(
        http_bind = %http_addr,
        bt_listen = %bundle.cfg.bt.listen_addr,
        require_private_torrents = bundle.cfg.daemon.require_private_torrents,
        public_discovery_compiled = monarr_bt::PUBLIC_DISCOVERY_COMPILED,
        "monarr-bt standalone daemon started"
    );

    axum::serve(listener, router)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .context("HTTP server failed")?;

    info!("shutdown signal received; draining BT engine and WAL");
    shutdown_standalone_bundle(&bundle).await;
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

    let bundle = boot_standalone_bundle(config_path).await?;
    let res = bundle.mcp.serve_stdio().await;
    shutdown_standalone_bundle(&bundle).await;
    res.map_err(Into::into)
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
    let status = resp.status();
    let body: Value = resp
        .json()
        .await
        .with_context(|| format!("invalid JSON response from {url} (HTTP {status})"))?;
    if !status.is_success() {
        bail!("HTTP {status} from {url}: {body}");
    }
    Ok(body)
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

    let rpc = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": "monarr_transfer_add",
            "arguments": arguments,
        }
    });

    let client = build_http_client(&mcp_url)?;
    let mut req = client
        .post(&mcp_url)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .json(&rpc);
    if let Some(tok) = token {
        req = req.bearer_auth(tok);
    }
    let resp = req
        .send()
        .await
        .with_context(|| format!("failed to reach monarr-bt MCP endpoint at {mcp_url}"))?;
    let status = resp.status();
    let payload: Value = resp
        .json()
        .await
        .with_context(|| format!("invalid JSON response from {mcp_url} (HTTP {status})"))?;
    if !status.is_success() {
        bail!("HTTP {status} from {mcp_url}: {payload}");
    }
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
    let out = result.get("structuredContent").unwrap_or(&result);
    println!("{}", serde_json::to_string_pretty(out)?);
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

    async fn build_test_harness(
        tmp: &TempDirGuard,
        token: Option<&str>,
    ) -> (Arc<StandaloneBtControlPlane>, Arc<McpServer>, axum::Router) {
        let mut cfg = StandaloneBtConfig::default();
        cfg.daemon.data_dir = tmp.path.join("data");
        cfg.bt.download_dir = tmp.path.join("downloads");
        cfg.bt.resume_dir = tmp.path.join("resume");
        cfg.bt.listen_addr = "127.0.0.1:0".to_string();
        cfg.daemon.download_roots = vec![cfg.bt.download_dir.clone()];
        cfg.mcp.auth_token = token.map(SecretString::new);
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
            &cfg.mcp.http_path,
        );
        (control, mcp, router)
    }

    #[test]
    fn init_creates_0600_config_and_0700_dirs_and_respects_force() {
        let tmp = TempDirGuard::new("init");
        let target = tmp.path.join("workspace");
        cmd_init(&target, false).expect("init succeeds");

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
        let tok_len = loaded
            .mcp
            .auth_token
            .as_ref()
            .map(|s| s.expose_secret().len())
            .unwrap_or(0);
        assert_eq!(tok_len, 64, "32-byte random hex token must be 64 hex chars");

        assert!(
            cmd_init(&target, false).is_err(),
            "must refuse overwrite without --force"
        );
        assert!(
            cmd_init(&target, true).is_ok(),
            "must overwrite with --force"
        );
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
        control
            .patch_config(json!({ "bt": { "use_default_strict_whitelist": true } }))
            .await
            .expect("enabling use_default_strict_whitelist succeeds");
        assert!(control
            .patch_config(json!({ "bt": { "use_default_strict_whitelist": false } }))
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

        server_task.abort();
    }
}
