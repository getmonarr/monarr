#![forbid(unsafe_code)]

mod capmail;
mod config;
mod control;
mod http;
mod qbit;

#[cfg(target_env = "musl")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

use anyhow::{bail, Context, Result};
use base64::Engine as _;
use capmail::{
    build_preset_claims, persist_revocation_in_db, probe_muddle_peer_with_config, random_hex_16,
    CapMailRuntime, PresetClaimOptions,
};
use chrono::{Duration as ChronoDuration, Utc};
use clap::{Parser, Subcommand, ValueEnum};
use config::{render_annotated_example_toml_with_topology, DeploymentMode, StandaloneBtConfig};
use control::StandaloneBtControlPlane;
use http::{build_router, HttpState};
use monarr_capmail::{
    attenuate_capability, decode_cap_token, encode_cap_token, load_or_create_key_0600,
    mint_capability, CapabilityPreset, ControlAttenuation, CAP_TOKEN_PREFIX,
};
use monarr_core::EventBus;
use monarr_db::Database;
use monarr_mcp::{McpServer, RemoteApprovalGate, MAX_MCP_MESSAGE_BYTES};
use monarr_metainfo::metainfo::MAX_TORRENT_BYTES;
use monarr_storage::StorageEngine;
use rand::RngCore;
use serde_json::{json, Value};
use std::io::Write as _;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context as TaskContext, Poll};
use std::time::Duration;
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, ReadBuf,
};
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
        /// Initialize for a remote torrent install (sets deployment_mode = "remote", required to enable [capmail])
        #[arg(long)]
        remote: bool,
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
    /// Manage CAPMail Ed25519 identity, scoped capability tokens (cap1.), revocations, and peers
    Capmail {
        #[command(subcommand)]
        action: CapmailCommands,
    },
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum CliCapabilityPreset {
    #[value(alias = "read-only", alias = "read_only")]
    Readonly,
    Arr,
    #[value(alias = "cross_seed")]
    CrossSeed,
    Operator,
}

impl From<CliCapabilityPreset> for CapabilityPreset {
    fn from(value: CliCapabilityPreset) -> Self {
        match value {
            CliCapabilityPreset::Readonly => CapabilityPreset::ReadOnly,
            CliCapabilityPreset::Arr => CapabilityPreset::Arr,
            CliCapabilityPreset::CrossSeed => CapabilityPreset::CrossSeed,
            CliCapabilityPreset::Operator => CapabilityPreset::Operator,
        }
    }
}

#[derive(Subcommand)]
enum CapmailCommands {
    /// Print this daemon's persistent Ed25519 CAPMail public key (creating 0600 .capmail.key if absent)
    Identity {
        /// Path to monarr-bt.toml
        #[arg(
            short,
            long,
            default_value = "monarr-bt.toml",
            env = "MONARR_BT_CONFIG"
        )]
        config: PathBuf,
    },
    /// Mint a signed scoped cap1.<b64url> control-plane capability token
    Mint {
        /// Path to monarr-bt.toml
        #[arg(
            short,
            long,
            default_value = "monarr-bt.toml",
            env = "MONARR_BT_CONFIG"
        )]
        config: PathBuf,
        /// Role preset template
        #[arg(long, value_enum)]
        preset: CliCapabilityPreset,
        /// Caller identity / mailbox subject
        #[arg(long, default_value = "agent@monarr-bt.local")]
        subject: String,
        /// Explicit token_id (random cap-<hex> generated when omitted)
        #[arg(long)]
        token_id: Option<String>,
        /// Optional parent_token_id for cascade revocation
        #[arg(long)]
        parent_token_id: Option<String>,
        /// Token lifetime in seconds
        #[arg(long, default_value_t = 3600)]
        ttl_secs: u64,
        /// Override allowed MCP tool names (repeatable)
        #[arg(long = "tool")]
        tools: Vec<String>,
        /// Override allowed HTTP scopes (repeatable)
        #[arg(long = "http-scope")]
        http_scopes: Vec<String>,
        /// Restrict canonical download roots (repeatable)
        #[arg(long = "download-root")]
        download_roots: Vec<PathBuf>,
        /// Explicitly allow destructive MCP tools
        #[arg(long, conflicts_with = "deny_destructive")]
        allow_destructive: bool,
        /// Explicitly forbid destructive MCP tools
        #[arg(long, conflicts_with = "allow_destructive")]
        deny_destructive: bool,
        /// Require out-of-band CAPMail HITL approval for destructive MCP tools
        #[arg(long)]
        require_remote_hitl: bool,
        /// Output only the raw cap1.<b64url> token string
        #[arg(long)]
        raw: bool,
    },
    /// Monotonically attenuate an existing cap1.<b64url> capability token
    Attenuate {
        /// Path to monarr-bt.toml
        #[arg(
            short,
            long,
            default_value = "monarr-bt.toml",
            env = "MONARR_BT_CONFIG"
        )]
        config: PathBuf,
        /// Existing cap1.<b64url> token (or "-" to read from stdin)
        #[arg(long)]
        token: String,
        /// Further restrict allowed MCP tool names (repeatable)
        #[arg(long = "tool", alias = "restrict-tool")]
        restrict_tools: Vec<String>,
        /// Further restrict allowed HTTP scopes (repeatable)
        #[arg(long = "http-scope", alias = "restrict-http-scope")]
        restrict_http_scopes: Vec<String>,
        /// Further restrict canonical download roots (repeatable)
        #[arg(long = "download-root", alias = "restrict-download-root")]
        restrict_download_roots: Vec<PathBuf>,
        /// Permanently deny destructive tools on the attenuated token
        #[arg(long)]
        deny_destructive: bool,
        /// Force out-of-band CAPMail HITL approval for destructive tools
        #[arg(long)]
        force_remote_hitl: bool,
        /// Narrow token lifetime to at most this many seconds from now
        #[arg(long)]
        ttl_secs: Option<u64>,
        /// Output only the raw attenuated cap1.<b64url> token string
        #[arg(long)]
        raw: bool,
    },
    /// Revoke a capability token by token_id (or cap1.<...>) on the running daemon or offline DB
    Revoke {
        /// Token ID or cap1.<b64url> token to revoke
        token_id: String,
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
        /// Optional audit reason for revocation
        #[arg(long)]
        reason: Option<String>,
        /// Persist revocation directly into local SQLite DB (only when daemon is stopped)
        #[arg(long)]
        offline: bool,
    },
    /// Probe a remote Muddle Box CAPMail discovery document (/.well-known/capmail.json)
    Probe {
        /// Path to monarr-bt.toml
        #[arg(
            short,
            long,
            default_value = "monarr-bt.toml",
            env = "MONARR_BT_CONFIG"
        )]
        config: PathBuf,
        /// Remote Muddle Box domain to probe
        #[arg(long)]
        domain: Option<String>,
        /// Explicit base URL override (defaults to [capmail].muddle_base_url)
        #[arg(long)]
        url: Option<String>,
        /// Optional expected Ed25519 public key (base64url) to verify against
        #[arg(long)]
        pubkey: Option<String>,
        /// Allow probing private/loopback HTTP(S) endpoints (for local testing)
        #[arg(long)]
        allow_private: bool,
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
            remote,
        } => cmd_init_with_topology(&dir, force, qbit, &qbit_url_base, remote),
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
        Commands::Capmail { action } => cmd_capmail(action).await,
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

#[cfg(test)]
fn cmd_init(dir: &Path, force: bool, qbit: bool, qbit_url_base: &str) -> Result<()> {
    cmd_init_with_topology(dir, force, qbit, qbit_url_base, false)
}

fn cmd_init_with_topology(
    dir: &Path,
    force: bool,
    qbit: bool,
    qbit_url_base: &str,
    remote_mode: bool,
) -> Result<()> {
    #[cfg(not(feature = "bt-public-bench"))]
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
    let rendered = render_annotated_example_toml_with_topology(
        &token,
        &abs_dir,
        qbit,
        qbit_url_base,
        remote_mode,
    );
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
    capmail: Arc<CapMailRuntime>,
    db: Database,
    cfg: StandaloneBtConfig,
    alert_cancel: CancellationToken,
    alert_bridge_task: tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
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

    let capmail_active = cfg.capmail_active();
    let capmail = CapMailRuntime::new(
        Arc::clone(&control.capmail_cfg),
        cfg.capmail_key_path(),
        db.clone(),
        capmail_active,
    )
    .await?;
    let alert_cancel = CancellationToken::new();
    let alert_bridge_task =
        capmail.spawn_event_alert_bridge(control.events.subscribe(), alert_cancel.clone());

    let mut mcp_server =
        McpServer::with_config_and_db(control.clone(), cfg.mcp.clone(), db.clone());
    if capmail_active {
        mcp_server = mcp_server
            .with_remote_approval_gate(Arc::clone(&capmail) as Arc<dyn RemoteApprovalGate>);
    }
    let mcp = Arc::new(mcp_server);
    control.registry.start_enabled().await;

    Ok(StandaloneEngineBundle {
        control,
        mcp,
        capmail,
        db,
        cfg,
        alert_cancel,
        alert_bridge_task: tokio::sync::Mutex::new(Some(alert_bridge_task)),
    })
}

async fn shutdown_standalone_bundle(bundle: &StandaloneEngineBundle) {
    bundle.alert_cancel.cancel();
    if let Some(handle) = bundle.alert_bridge_task.lock().await.take() {
        let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
    }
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
        Arc::clone(&bundle.capmail),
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
    #[cfg(feature = "bt-public-bench")]
    tracing::warn!(
        "NON-PRODUCTION SOAK/BENCH BUILD ACTIVE: bt-public-bench compiled with bt-public-discovery (public DHT/PEX/WebSeed allowed; private=1 torrents hard-quarantined)"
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

struct StdinChannelReader {
    rx: tokio::sync::mpsc::Receiver<std::io::Result<Vec<u8>>>,
    buf: Vec<u8>,
    pos: usize,
}

impl StdinChannelReader {
    /// Spawn a detached OS thread so dropping the Tokio runtime on SIGTERM never
    /// blocks waiting for `tokio::io::stdin()`'s `spawn_blocking` read to hit EOF.
    fn spawn() -> Self {
        let (tx, rx) = tokio::sync::mpsc::channel(16);
        let _ = std::thread::Builder::new()
            .name("mcp-stdin".to_string())
            .spawn(move || {
                let mut stdin = std::io::stdin();
                let mut tmp = [0u8; 8192];
                loop {
                    match std::io::Read::read(&mut stdin, &mut tmp) {
                        Ok(0) => break,
                        Ok(n) => {
                            if tx.blocking_send(Ok(tmp[..n].to_vec())).is_err() {
                                break;
                            }
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(e) => {
                            let _ = tx.blocking_send(Err(e));
                            break;
                        }
                    }
                }
            });
        Self {
            rx,
            buf: Vec::new(),
            pos: 0,
        }
    }
}

impl AsyncRead for StdinChannelReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        out: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        loop {
            if self.pos < self.buf.len() {
                let avail = &self.buf[self.pos..];
                let n = avail.len().min(out.remaining());
                out.put_slice(&avail[..n]);
                self.pos += n;
                if self.pos == self.buf.len() {
                    self.buf.clear();
                    self.pos = 0;
                }
                return Poll::Ready(Ok(()));
            }
            match self.rx.poll_recv(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(None) => return Poll::Ready(Ok(())),
                Poll::Ready(Some(Err(e))) => return Poll::Ready(Err(e)),
                Poll::Ready(Some(Ok(chunk))) => {
                    self.buf = chunk;
                    self.pos = 0;
                }
            }
        }
    }
}

async fn run_mcp_stdio_streams_until_shutdown<R, W, F>(
    mcp: Arc<McpServer>,
    reader: R,
    writer: W,
    shutdown_fut: F,
) -> Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
    F: std::future::Future<Output = ()>,
{
    tokio::select! {
        res = mcp.serve_stdio_streams(reader, writer) => res.map_err(Into::into),
        () = shutdown_fut => {
            info!("shutdown signal received; stopping embedded MCP stdio server");
            Ok(())
        }
    }
}

async fn run_mcp_stdio_until_shutdown<F>(mcp: Arc<McpServer>, shutdown_fut: F) -> Result<()>
where
    F: std::future::Future<Output = ()>,
{
    let reader = BufReader::new(StdinChannelReader::spawn());
    let writer = tokio::io::stdout();
    run_mcp_stdio_streams_until_shutdown(mcp, reader, writer, shutdown_fut).await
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

fn ensure_remote_capmail_topology(cfg: &StandaloneBtConfig) -> Result<()> {
    if cfg.daemon.deployment_mode != DeploymentMode::Remote {
        bail!(
            "CAPMail is strictly restricted to remote torrent client installs ([daemon].deployment_mode = \"remote\"). Current config uses deployment_mode = \"{}\".",
            cfg.daemon.deployment_mode.as_str()
        );
    }
    Ok(())
}

fn execute_capmail_identity(config_path: &Path) -> Result<Value> {
    let cfg = StandaloneBtConfig::load(config_path)?;
    ensure_remote_capmail_topology(&cfg)?;
    ensure_dir_0700(&cfg.daemon.data_dir)?;
    let key_path = cfg.capmail_key_path();
    let key = load_or_create_key_0600(&key_path)?;
    Ok(json!({
        "node_domain": cfg.capmail.node_domain,
        "key_path": key_path.display().to_string(),
        "public_key_b64": key.public_key_b64(),
    }))
}

#[allow(clippy::too_many_arguments)]
fn execute_capmail_mint(
    config_path: &Path,
    preset: CapabilityPreset,
    subject: &str,
    token_id: Option<&str>,
    parent_token_id: Option<&str>,
    ttl_secs: u64,
    tools: Vec<String>,
    http_scopes: Vec<String>,
    download_roots: Vec<PathBuf>,
    override_allow_destructive: Option<bool>,
    require_remote_hitl: bool,
) -> Result<Value> {
    let cfg = StandaloneBtConfig::load(config_path)?;
    ensure_remote_capmail_topology(&cfg)?;
    ensure_dir_0700(&cfg.daemon.data_dir)?;
    let key = load_or_create_key_0600(&cfg.capmail_key_path())?;
    let tid = token_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("cap-{}", random_hex_16()));

    let claims = build_preset_claims(PresetClaimOptions {
        preset,
        token_id: tid,
        parent_token_id: parent_token_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        issuer_domain: cfg.capmail.node_domain.clone(),
        subject: subject.trim().to_string(),
        ttl_secs,
        override_tools: if tools.is_empty() { None } else { Some(tools) },
        override_http_scopes: if http_scopes.is_empty() {
            None
        } else {
            Some(http_scopes)
        },
        override_download_roots: if download_roots.is_empty() {
            None
        } else {
            Some(download_roots)
        },
        override_allow_destructive,
        require_remote_hitl,
    })?;

    let signed = mint_capability(&key, claims)?;
    let scope = signed.effective_scope()?;
    let encoded = encode_cap_token(&signed)?;
    Ok(json!({
        "token": encoded,
        "token_id": signed.claims.token_id,
        "parent_token_id": signed.claims.parent_token_id,
        "preset": signed.claims.preset,
        "issuer_domain": signed.claims.issuer_domain,
        "subject": signed.claims.subject,
        "expires_at": signed.claims.expires_at,
        "effective_scope": scope,
    }))
}

#[allow(clippy::too_many_arguments)]
fn execute_capmail_attenuate(
    config_path: &Path,
    raw_token: &str,
    restrict_tools: Vec<String>,
    restrict_http_scopes: Vec<String>,
    restrict_download_roots: Vec<PathBuf>,
    deny_destructive: bool,
    force_remote_hitl: bool,
    ttl_secs: Option<u64>,
) -> Result<Value> {
    let cfg = StandaloneBtConfig::load(config_path)?;
    ensure_remote_capmail_topology(&cfg)?;
    let key = load_or_create_key_0600(&cfg.capmail_key_path())?;
    let token = decode_cap_token(raw_token)?;
    let expires_at = match ttl_secs {
        Some(0) => bail!("--ttl-secs must be >= 1"),
        Some(secs) => Some(Utc::now() + ChronoDuration::seconds(secs.min(365 * 24 * 3600) as i64)),
        None => None,
    };

    let restriction = ControlAttenuation {
        restrict_tools: if restrict_tools.is_empty() {
            None
        } else {
            Some(restrict_tools)
        },
        restrict_http_scopes: if restrict_http_scopes.is_empty() {
            None
        } else {
            Some(restrict_http_scopes)
        },
        restrict_download_roots: if restrict_download_roots.is_empty() {
            None
        } else {
            Some(restrict_download_roots)
        },
        deny_destructive,
        force_remote_hitl,
        expires_at,
    };
    let attenuated = attenuate_capability(&key, &token, restriction)?;
    let scope = attenuated.effective_scope()?;
    let encoded = encode_cap_token(&attenuated)?;
    Ok(json!({
        "token": encoded,
        "token_id": attenuated.claims.token_id,
        "attenuation_count": attenuated.attenuations.len(),
        "effective_scope": scope,
    }))
}

async fn execute_capmail_revoke(
    token_or_id: &str,
    config_path: &Path,
    url_override: Option<&str>,
    reason: Option<&str>,
    offline: bool,
) -> Result<Value> {
    let trimmed = token_or_id.trim();
    if trimmed.is_empty() {
        bail!("token_id must not be empty");
    }
    if config_path.exists() || offline || url_override.is_none() {
        let cfg = StandaloneBtConfig::load(config_path)?;
        ensure_remote_capmail_topology(&cfg)?;
    }
    let tid = if trimmed.starts_with(CAP_TOKEN_PREFIX) {
        decode_cap_token(trimmed)?.claims.token_id
    } else {
        trimmed.to_string()
    };

    if !offline {
        let (base_url, bearer_token) = resolve_remote_target(config_path, url_override, "")?;
        let endpoint = format!("{base_url}/api/v1/capmail/revoke");
        let client = build_http_client(&endpoint)?;
        let mut req = client
            .post(&endpoint)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .json(&json!({
                "token_id": tid,
                "reason": reason,
            }));
        if let Some(tok) = bearer_token {
            req = req.bearer_auth(tok);
        }

        match req.send().await {
            Ok(resp) => {
                let status = resp.status();
                let payload: Value = resp.json().await.with_context(|| {
                    format!("invalid JSON response from {endpoint} (HTTP {status})")
                })?;
                if !status.is_success() {
                    bail!("HTTP {status} from {endpoint}: {payload}");
                }
                return Ok(payload);
            }
            Err(err) if err.is_connect() && url_override.is_none() => {
                warn!(
                    endpoint = %endpoint,
                    "running monarr-bt daemon unreachable; falling back to offline local DB revocation"
                );
            }
            Err(err) => {
                return Err(err).with_context(|| {
                    format!(
                        "failed to reach monarr-bt daemon at {endpoint} (pass --offline if the daemon is stopped)"
                    )
                });
            }
        }
    }

    let cfg = StandaloneBtConfig::load(config_path)?;
    let db = Database::open(&cfg.db_path()).with_context(|| {
        format!(
            "failed to open '{}' (monarr.db enforces EXCLUSIVE lock; if `monarr-bt serve` is running, omit --offline or pass --url)",
            cfg.db_path().display()
        )
    })?;
    let rec = persist_revocation_in_db(&db, &tid, reason, "cli-offline").await?;
    let _ = db.checkpoint_truncate().await;
    Ok(json!({
        "ok": true,
        "mode": "offline_db",
        "revocation": rec,
    }))
}

async fn execute_capmail_probe(
    config_path: &Path,
    domain_override: Option<&str>,
    url_override: Option<&str>,
    pubkey_override: Option<&str>,
    allow_private_override: bool,
) -> Result<Value> {
    let cfg = if config_path.exists() {
        let loaded = StandaloneBtConfig::load(config_path)?;
        ensure_remote_capmail_topology(&loaded)?;
        loaded
    } else if url_override.is_some() || domain_override.is_some() {
        StandaloneBtConfig::default()
    } else {
        let loaded = StandaloneBtConfig::load(config_path)?;
        ensure_remote_capmail_topology(&loaded)?;
        loaded
    };

    let discovered = probe_muddle_peer_with_config(
        &cfg.capmail,
        domain_override,
        url_override,
        pubkey_override,
        allow_private_override,
    )
    .await?;
    Ok(serde_json::to_value(discovered)?)
}

async fn cmd_capmail(action: CapmailCommands) -> Result<()> {
    match action {
        CapmailCommands::Identity { config } => {
            let out = execute_capmail_identity(&config)?;
            println!("{}", serde_json::to_string_pretty(&out)?);
            Ok(())
        }
        CapmailCommands::Mint {
            config,
            preset,
            subject,
            token_id,
            parent_token_id,
            ttl_secs,
            tools,
            http_scopes,
            download_roots,
            allow_destructive,
            deny_destructive,
            require_remote_hitl,
            raw,
        } => {
            let override_destructive = if allow_destructive {
                Some(true)
            } else if deny_destructive {
                Some(false)
            } else {
                None
            };
            let out = execute_capmail_mint(
                &config,
                preset.into(),
                &subject,
                token_id.as_deref(),
                parent_token_id.as_deref(),
                ttl_secs,
                tools,
                http_scopes,
                download_roots,
                override_destructive,
                require_remote_hitl,
            )?;
            if raw {
                println!("{}", out["token"].as_str().unwrap_or_default());
            } else {
                println!("{}", serde_json::to_string_pretty(&out)?);
            }
            Ok(())
        }
        CapmailCommands::Attenuate {
            config,
            token,
            restrict_tools,
            restrict_http_scopes,
            restrict_download_roots,
            deny_destructive,
            force_remote_hitl,
            ttl_secs,
            raw,
        } => {
            let token_input = if token.trim() == "-" {
                std::io::read_to_string(std::io::stdin())
                    .context("failed to read cap1 token from stdin")?
            } else {
                token
            };
            let out = execute_capmail_attenuate(
                &config,
                &token_input,
                restrict_tools,
                restrict_http_scopes,
                restrict_download_roots,
                deny_destructive,
                force_remote_hitl,
                ttl_secs,
            )?;
            if raw {
                println!("{}", out["token"].as_str().unwrap_or_default());
            } else {
                println!("{}", serde_json::to_string_pretty(&out)?);
            }
            Ok(())
        }
        CapmailCommands::Revoke {
            token_id,
            config,
            url,
            reason,
            offline,
        } => {
            let out = execute_capmail_revoke(
                &token_id,
                &config,
                url.as_deref(),
                reason.as_deref(),
                offline,
            )
            .await?;
            println!("{}", serde_json::to_string_pretty(&out)?);
            Ok(())
        }
        CapmailCommands::Probe {
            config,
            domain,
            url,
            pubkey,
            allow_private,
        } => {
            let out = execute_capmail_probe(
                &config,
                domain.as_deref(),
                url.as_deref(),
                pubkey.as_deref(),
                allow_private,
            )
            .await?;
            println!("{}", serde_json::to_string_pretty(&out)?);
            Ok(())
        }
    }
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
    use monarr_capmail::SemanticCard;
    use monarr_core::{AddTransferRequest, MonarrError, SecretString, TransferSource};
    #[cfg(not(feature = "bt-public-bench"))]
    use monarr_core::{DeletePolicy, ModuleId, TransferAction};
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
        let capmail_active = cfg.capmail_active();
        let capmail = CapMailRuntime::new(
            Arc::clone(&control.capmail_cfg),
            cfg.capmail_key_path(),
            db.clone(),
            capmail_active,
        )
        .await
        .expect("build capmail runtime");
        let mut mcp_builder = McpServer::with_config_and_db(control.clone(), cfg.mcp.clone(), db);
        if capmail_active {
            mcp_builder = mcp_builder
                .with_remote_approval_gate(Arc::clone(&capmail) as Arc<dyn RemoteApprovalGate>);
        }
        let mcp = Arc::new(mcp_builder);
        let router = build_router(
            HttpState::new(Arc::clone(&control), Arc::clone(&mcp), capmail, None),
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

    #[cfg(not(feature = "bt-public-bench"))]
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

    #[cfg(not(feature = "bt-public-bench"))]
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

    #[cfg(not(feature = "bt-public-bench"))]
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

    #[cfg(not(feature = "bt-public-bench"))]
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
deployment_mode = "remote"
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

    struct MockMuddleState {
        key: monarr_capmail::DaemonEd25519Key,
        domain: String,
        base_url: tokio::sync::RwLock<String>,
        delivered_cards: tokio::sync::Mutex<Vec<(String, SemanticCard)>>,
    }

    async fn spawn_mock_muddle_server(
        domain: &str,
    ) -> (Arc<MockMuddleState>, String, tokio::task::JoinHandle<()>) {
        use axum::{
            extract::State,
            http::{HeaderMap, HeaderValue, StatusCode},
            routing::{get, post},
            Json, Router,
        };
        use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64URL, Engine as _};
        use monarr_capmail::{
            payload_blake3_hex, sign_receipt, verify_knock_pow, A2aAgentCard, DaemonEd25519Key,
            DeliveryRequest, DiscoveryDocument, CAPMAIL_PROTOCOL_EPOCH, DEFAULT_MUDDLE_VERSION,
            HEADER_CAPMAIL_EPOCH, HEADER_MUDDLE_VERSION, MIN_SUPPORTED_MUDDLE_VERSION,
        };

        let key = DaemonEd25519Key::generate().unwrap();
        let state = Arc::new(MockMuddleState {
            key,
            domain: domain.to_string(),
            base_url: tokio::sync::RwLock::new(String::new()),
            delivered_cards: tokio::sync::Mutex::new(Vec::new()),
        });

        async fn well_known(
            State(st): State<Arc<MockMuddleState>>,
        ) -> (HeaderMap, Json<DiscoveryDocument>) {
            let base = st.base_url.read().await.clone();
            let mut headers = HeaderMap::new();
            headers.insert(
                HEADER_MUDDLE_VERSION,
                HeaderValue::from_static(DEFAULT_MUDDLE_VERSION),
            );
            headers.insert(HEADER_CAPMAIL_EPOCH, HeaderValue::from_static("1"));
            (
                headers,
                Json(DiscoveryDocument {
                    protocol: "capmail".into(),
                    version: "0.1".into(),
                    muddle_version: DEFAULT_MUDDLE_VERSION.into(),
                    protocol_epoch: CAPMAIL_PROTOCOL_EPOCH,
                    min_supported_muddle_version: MIN_SUPPORTED_MUDDLE_VERSION.into(),
                    domain: st.domain.clone(),
                    identity_public_key: st.key.public_key_b64(),
                    deliver_endpoint: format!("{base}/capmail/deliver"),
                    keypackages_endpoint: format!("{base}/capmail/keypackages/{{mailbox}}"),
                    renew_endpoint: format!("{base}/capmail/renew"),
                    key_rotation: None,
                    mls_ciphersuite: "MLS_128_DHKEMX25519_AES128GCM_SHA256_Ed25519".into(),
                    zero_knowledge_mode: true,
                    cold_knock_pow_bits: 4,
                    a2a_agent_card: A2aAgentCard {
                        supported_cards: vec![
                            "markdown".into(),
                            "a2a_approval_request".into(),
                            "a2a_approval_decision".into(),
                        ],
                        async_store_and_forward: true,
                        capability_required: false,
                    },
                }),
            )
        }

        async fn deliver(
            State(st): State<Arc<MockMuddleState>>,
            Json(req): Json<DeliveryRequest>,
        ) -> (StatusCode, HeaderMap, Json<Value>) {
            let payload_bytes = B64URL.decode(req.payload_b64.as_bytes()).unwrap();
            let payload_hash = payload_blake3_hex(&payload_bytes);
            if let Some(ref knock) = req.knock {
                assert!(
                    verify_knock_pow(&req.sender, &req.recipient, &payload_hash, knock.nonce, 4),
                    "mock muddle server expected valid PoW"
                );
            }
            let card: monarr_capmail::SemanticCard =
                serde_json::from_slice(&payload_bytes).unwrap();
            st.delivered_cards
                .lock()
                .await
                .push((req.recipient.clone(), card));
            let disposition = if req.capability.is_some() {
                "delivered"
            } else {
                "quarantined_front_porch"
            };
            let receipt = sign_receipt(
                &st.key,
                &st.domain,
                &req.recipient,
                disposition,
                &payload_hash,
                DEFAULT_MUDDLE_VERSION,
            );
            let mut headers = HeaderMap::new();
            headers.insert(
                HEADER_MUDDLE_VERSION,
                HeaderValue::from_static(DEFAULT_MUDDLE_VERSION),
            );
            headers.insert(HEADER_CAPMAIL_EPOCH, HeaderValue::from_static("1"));
            (
                StatusCode::OK,
                headers,
                Json(serde_json::to_value(receipt).unwrap()),
            )
        }

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");
        *state.base_url.write().await = base_url.clone();

        let router = Router::new()
            .route("/.well-known/capmail.json", get(well_known))
            .route("/capmail/deliver", post(deliver))
            .with_state(Arc::clone(&state));
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        (state, base_url, task)
    }

    async fn build_capmail_test_harness(
        tmp: &TempDirGuard,
        mcp_token: Option<&str>,
        mut capmail_cfg: crate::config::CapMailConfig,
    ) -> (
        Arc<StandaloneBtControlPlane>,
        Arc<McpServer>,
        Arc<CapMailRuntime>,
        StandaloneBtConfig,
        axum::Router,
    ) {
        let mut cfg = StandaloneBtConfig::default();
        cfg.daemon.deployment_mode = DeploymentMode::Remote;
        cfg.daemon.data_dir = tmp.path.join("data");
        cfg.bt.download_dir = tmp.path.join("downloads");
        cfg.bt.resume_dir = tmp.path.join("resume");
        cfg.bt.listen_addr = "127.0.0.1:0".to_string();
        cfg.daemon.download_roots = vec![cfg.bt.download_dir.clone()];
        cfg.mcp.auth_token = mcp_token.map(SecretString::new);
        capmail_cfg.enabled = true;
        cfg.capmail = capmail_cfg;
        cfg.validate().expect("capmail test config validates");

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
        let capmail = CapMailRuntime::new(
            Arc::clone(&control.capmail_cfg),
            cfg.capmail_key_path(),
            db.clone(),
            cfg.capmail_active(),
        )
        .await
        .expect("build capmail runtime");
        let mcp = Arc::new(
            McpServer::with_config_and_db(control.clone(), cfg.mcp.clone(), db)
                .with_remote_approval_gate(Arc::clone(&capmail) as Arc<dyn RemoteApprovalGate>),
        );
        let router = build_router(
            HttpState::new(
                Arc::clone(&control),
                Arc::clone(&mcp),
                Arc::clone(&capmail),
                None,
            ),
            &cfg,
        );
        (control, mcp, capmail, cfg, router)
    }

    #[cfg(not(feature = "bt-public-bench"))]
    #[tokio::test]
    async fn cap1_auth_before_parse_scopes_attenuation_download_roots_and_revocation() {
        let tmp = TempDirGuard::new("cap1-auth");
        let flat_token = generate_hex_token_32();
        let (_control, _mcp, capmail, cfg, router) =
            build_capmail_test_harness(&tmp, Some(&flat_token), Default::default()).await;

        let movies_dir = cfg.bt.download_dir.join("movies");
        let tv_dir = cfg.bt.download_dir.join("tv");
        std::fs::create_dir_all(&movies_dir).unwrap();
        std::fs::create_dir_all(&tv_dir).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });

        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        // 1. Auth-before-parse: invalid JSON + missing/bad/forged cap1 token must return 401 (never -32700 parse error).
        let rogue_key = monarr_capmail::DaemonEd25519Key::generate().unwrap();
        let rogue_claims = build_preset_claims(PresetClaimOptions {
            preset: CapabilityPreset::Operator,
            token_id: "tok-rogue".into(),
            parent_token_id: None,
            issuer_domain: cfg.capmail.node_domain.clone(),
            subject: "rogue@example.com".into(),
            ttl_secs: 300,
            override_tools: None,
            override_http_scopes: None,
            override_download_roots: None,
            override_allow_destructive: None,
            require_remote_hitl: false,
        })
        .unwrap();
        let rogue_tok =
            encode_cap_token(&mint_capability(&rogue_key, rogue_claims).unwrap()).unwrap();

        for bad_hdr in [None, Some("cap1.not-valid-b64"), Some(rogue_tok.as_str())] {
            let mut req = client
                .post(format!("{base_url}/mcp"))
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body("{broken-json");
            if let Some(tok) = bad_hdr {
                req = req.bearer_auth(tok);
            }
            let resp = req.send().await.unwrap();
            assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);
        }

        // 2. ReadOnly cap1 token filters tools/list, permits monarr_status, denies monarr_transfer_add & /api/v1/capmail/revoke.
        let key = load_or_create_key_0600(&cfg.capmail_key_path()).unwrap();
        let ro_claims = build_preset_claims(PresetClaimOptions {
            preset: CapabilityPreset::ReadOnly,
            token_id: "tok-ro-1".into(),
            parent_token_id: None,
            issuer_domain: cfg.capmail.node_domain.clone(),
            subject: "reader@muddle.example".into(),
            ttl_secs: 600,
            override_tools: None,
            override_http_scopes: None,
            override_download_roots: None,
            override_allow_destructive: None,
            require_remote_hitl: false,
        })
        .unwrap();
        let ro_tok = encode_cap_token(&mint_capability(&key, ro_claims).unwrap()).unwrap();

        let ro_list: Value = client
            .post(format!("{base_url}/mcp"))
            .bearer_auth(&ro_tok)
            .json(&json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let ro_names: Vec<&str> = ro_list["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();
        assert!(ro_names.contains(&"monarr_status"));
        assert!(!ro_names.contains(&"monarr_transfer_add"));
        assert!(!ro_names.contains(&"monarr_config_patch"));

        let ro_status: Value = client
            .post(format!("{base_url}/mcp"))
            .bearer_auth(&ro_tok)
            .json(&json!({
                "jsonrpc": "2.0", "id": 2, "method": "tools/call",
                "params": { "name": "monarr_status", "arguments": {} }
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(ro_status["result"]["isError"], false);

        let ro_add: Value = client
            .post(format!("{base_url}/mcp"))
            .bearer_auth(&ro_tok)
            .json(&json!({
                "jsonrpc": "2.0", "id": 3, "method": "tools/call",
                "params": { "name": "monarr_transfer_add", "arguments": { "torrent_base64": "AA==" } }
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(ro_add["result"]["isError"], true);
        assert_eq!(
            ro_add["result"]["structuredContent"]["code"],
            "CAPABILITY_SCOPE_DENIED"
        );

        let ro_revoke = client
            .post(format!("{base_url}/api/v1/capmail/revoke"))
            .bearer_auth(&ro_tok)
            .json(&json!({ "token_id": "tok-other" }))
            .send()
            .await
            .unwrap();
        assert_eq!(ro_revoke.status(), reqwest::StatusCode::FORBIDDEN);

        // 3. Arr cap1 token enforces allowed_download_roots and allow_destructive = false.
        let arr_claims = build_preset_claims(PresetClaimOptions {
            preset: CapabilityPreset::Arr,
            token_id: "tok-arr-1".into(),
            parent_token_id: None,
            issuer_domain: cfg.capmail.node_domain.clone(),
            subject: "sonarr@muddle.example".into(),
            ttl_secs: 600,
            override_tools: None,
            override_http_scopes: None,
            override_download_roots: Some(vec![movies_dir.clone()]),
            override_allow_destructive: None,
            require_remote_hitl: false,
        })
        .unwrap();
        let arr_tok = encode_cap_token(&mint_capability(&key, arr_claims).unwrap()).unwrap();
        let priv_b64 = base64::engine::general_purpose::STANDARD.encode(sample_torrent_bytes(
            "movie-release",
            "https://good.tracker/announce",
            true,
        ));

        // Outside allowed_download_roots -> POLICY_BLOCKED.
        let bad_root_res: Value = client
            .post(format!("{base_url}/mcp"))
            .bearer_auth(&arr_tok)
            .json(&json!({
                "jsonrpc": "2.0", "id": 4, "method": "tools/call",
                "params": {
                    "name": "monarr_transfer_add",
                    "arguments": {
                        "torrent_base64": priv_b64,
                        "save_path": tv_dir.display().to_string(),
                        "paused": true
                    }
                }
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(bad_root_res["result"]["isError"], true);
        assert_eq!(
            bad_root_res["result"]["structuredContent"]["code"],
            "POLICY_BLOCKED"
        );

        // Inside allowed_download_roots -> succeeds.
        let ok_add: Value = client
            .post(format!("{base_url}/mcp"))
            .bearer_auth(&arr_tok)
            .json(&json!({
                "jsonrpc": "2.0", "id": 5, "method": "tools/call",
                "params": {
                    "name": "monarr_transfer_add",
                    "arguments": {
                        "torrent_base64": priv_b64,
                        "save_path": movies_dir.display().to_string(),
                        "paused": true
                    }
                }
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(ok_add["result"]["isError"], false);
        let hash = ok_add["result"]["structuredContent"]["info_hash"]
            .as_str()
            .unwrap()
            .to_string();

        // Destructive remove denied by allow_destructive=false.
        let deny_rm: Value = client
            .post(format!("{base_url}/mcp"))
            .bearer_auth(&arr_tok)
            .json(&json!({
                "jsonrpc": "2.0", "id": 6, "method": "tools/call",
                "params": {
                    "name": "monarr_transfer_control",
                    "arguments": { "info_hash": hash, "action": "remove" }
                }
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(deny_rm["result"]["isError"], true);
        assert_eq!(
            deny_rm["result"]["structuredContent"]["code"],
            "CAPABILITY_DESTRUCTIVE_DENIED"
        );

        // 4. Parent revocation cascades to child tokens and persists in SQLite KV.
        let parent_claims = build_preset_claims(PresetClaimOptions {
            preset: CapabilityPreset::Operator,
            token_id: "tok-parent-1".into(),
            parent_token_id: None,
            issuer_domain: cfg.capmail.node_domain.clone(),
            subject: "parent@muddle.example".into(),
            ttl_secs: 600,
            override_tools: None,
            override_http_scopes: None,
            override_download_roots: None,
            override_allow_destructive: None,
            require_remote_hitl: false,
        })
        .unwrap();
        let _parent_tok = encode_cap_token(&mint_capability(&key, parent_claims).unwrap()).unwrap();
        let child_claims = build_preset_claims(PresetClaimOptions {
            preset: CapabilityPreset::ReadOnly,
            token_id: "tok-child-1".into(),
            parent_token_id: Some("tok-parent-1".into()),
            issuer_domain: cfg.capmail.node_domain.clone(),
            subject: "child@muddle.example".into(),
            ttl_secs: 600,
            override_tools: None,
            override_http_scopes: None,
            override_download_roots: None,
            override_allow_destructive: None,
            require_remote_hitl: false,
        })
        .unwrap();
        let child_signed = attenuate_capability(
            &key,
            &mint_capability(&key, child_claims).unwrap(),
            ControlAttenuation {
                restrict_tools: Some(vec!["monarr_status".into()]),
                ..Default::default()
            },
        )
        .unwrap();
        let child_tok = encode_cap_token(&child_signed).unwrap();

        // Child works initially on /api/v1/capmail/status and /mcp.
        let child_status = client
            .get(format!("{base_url}/api/v1/capmail/status"))
            .bearer_auth(&child_tok)
            .send()
            .await
            .unwrap();
        assert_eq!(child_status.status(), reqwest::StatusCode::OK);

        // Flat operator revokes parent via POST /api/v1/capmail/revoke.
        let rev_resp = client
            .post(format!("{base_url}/api/v1/capmail/revoke"))
            .bearer_auth(&flat_token)
            .json(&json!({ "token_id": "tok-parent-1", "reason": "compromised" }))
            .send()
            .await
            .unwrap();
        assert_eq!(rev_resp.status(), reqwest::StatusCode::OK);

        // Child is now rejected with 401 capability_parent_revoked!
        let child_after = client
            .post(format!("{base_url}/mcp"))
            .bearer_auth(&child_tok)
            .json(&json!({
                "jsonrpc": "2.0", "id": 7, "method": "tools/call",
                "params": { "name": "monarr_status", "arguments": {} }
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(child_after.status(), reqwest::StatusCode::UNAUTHORIZED);
        let err_body: Value = child_after.json().await.unwrap();
        assert_eq!(err_body["error"], "capability_parent_revoked");

        let snap = capmail.status_snapshot().await;
        assert!(snap.counters.auth_denials >= 4);
        assert_eq!(snap.revoked_tokens_count, 1);

        server_task.abort();
    }

    #[cfg(not(feature = "bt-public-bench"))]
    #[tokio::test]
    async fn capmail_remote_hitl_approval_approve_deny_deny_and_revoke_replay_409_and_mismatch() {
        use monarr_capmail::{canonical_args_sha256, sign_approval_decision, DaemonEd25519Key};

        let tmp = TempDirGuard::new("capmail-hitl");
        let flat_token = generate_hex_token_32();
        let (muddle_state, muddle_url, muddle_task) =
            spawn_mock_muddle_server("muddle.example").await;
        let approver_key = DaemonEd25519Key::generate().unwrap();
        let untrusted_key = DaemonEd25519Key::generate().unwrap();

        let mut trusted_approvers = BTreeMap::new();
        trusted_approvers.insert(
            "approver@muddle.example".into(),
            approver_key.public_key_b64(),
        );
        let cap_cfg = crate::config::CapMailConfig {
            enabled: true,
            node_domain: "monarr-bt.local".into(),
            muddle_base_url: Some(muddle_url),
            muddle_server_pubkey_b64: Some(muddle_state.key.public_key_b64()),
            approval_recipient: Some("approver@muddle.example".into()),
            trusted_approvers,
            require_remote_approval_for_destructive: true,
            require_webauthn_for_approval: true,
            allow_private_endpoints: true,
            ..Default::default()
        };

        let (control, _mcp, capmail, cfg, router) =
            build_capmail_test_harness(&tmp, Some(&flat_token), cap_cfg).await;
        assert_eq!(
            capmail
                .probe_muddle_peer(Some("muddle.example"), None, None, false)
                .await
                .unwrap()
                .domain,
            "muddle.example"
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });

        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let key = load_or_create_key_0600(&cfg.capmail_key_path()).unwrap();

        let op_claims = build_preset_claims(PresetClaimOptions {
            preset: CapabilityPreset::Operator,
            token_id: "tok-hitl-op-1".into(),
            parent_token_id: None,
            issuer_domain: cfg.capmail.node_domain.clone(),
            subject: "agent@muddle.example".into(),
            ttl_secs: 600,
            override_tools: None,
            override_http_scopes: None,
            override_download_roots: None,
            override_allow_destructive: None,
            require_remote_hitl: true,
        })
        .unwrap();
        let op_tok = encode_cap_token(&mint_capability(&key, op_claims).unwrap()).unwrap();

        // Add two private transfers to delete in approve/inline/deny tests.
        let add_transfer = |name: &str| {
            let priv_b = sample_torrent_bytes(name, "https://good.tracker/announce", true);
            AddTransferRequest {
                source: TransferSource::TorrentBytes(priv_b),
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
            }
        };
        let t1 = control
            .add_transfer(add_transfer("hitl-rel-1"))
            .await
            .unwrap();
        let t2 = control
            .add_transfer(add_transfer("hitl-rel-2"))
            .await
            .unwrap();

        let rm_args_1 = json!({
            "info_hash": t1.info_hash,
            "action": "remove",
            "delete_policy": "torrent_only"
        });
        let expected_sha1 = canonical_args_sha256("monarr_transfer_control", &rm_args_1);

        // 1. First destructive call returns Pending, does NOT delete t1, and delivers A2aApprovalRequest to mock Muddle.
        let pending_1: Value = client
            .post(format!("{base_url}/mcp"))
            .bearer_auth(&op_tok)
            .json(&json!({
                "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": { "name": "monarr_transfer_control", "arguments": rm_args_1 }
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(pending_1["result"]["isError"], false);
        assert_eq!(
            pending_1["result"]["structuredContent"]["remote_approval_required"],
            true
        );
        assert_eq!(
            pending_1["result"]["structuredContent"]["receipt_verified"],
            true
        );
        assert_eq!(
            pending_1["result"]["structuredContent"]["dispatched_to"],
            "approver@muddle.example"
        );
        let aid1 = pending_1["result"]["structuredContent"]["approval_id"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(
            pending_1["result"]["structuredContent"]["args_sha256"],
            expected_sha1
        );
        assert_eq!(control.list_transfers().await.unwrap().len(), 2);

        {
            let cards = muddle_state.delivered_cards.lock().await;
            assert!(cards.iter().any(|(rcpt, c)| {
                rcpt == "approver@muddle.example"
                    && matches!(c, SemanticCard::A2aApprovalRequest { task_id, .. } if task_id == &aid1)
            }));
        }

        // 2. Oversized POST (>64 KiB) to /api/v1/capmail/approvals/decision -> 413 Payload Too Large.
        let oversized = vec![b' '; 70 * 1024];
        let resp_413 = client
            .post(format!("{base_url}/api/v1/capmail/approvals/decision"))
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(oversized)
            .send()
            .await
            .unwrap();
        assert_eq!(resp_413.status(), reqwest::StatusCode::PAYLOAD_TOO_LARGE);

        // 3. Untrusted approver -> 403.
        let untrusted_card = sign_approval_decision(
            &untrusted_key,
            &aid1,
            "monarr-bt.local",
            "tok-hitl-op-1",
            &expected_sha1,
            "approve",
            "stranger@evil.example",
            None,
            300,
            true,
        )
        .unwrap();
        let resp_untrusted = client
            .post(format!("{base_url}/api/v1/capmail/approvals/decision"))
            .json(&untrusted_card)
            .send()
            .await
            .unwrap();
        assert_eq!(resp_untrusted.status(), reqwest::StatusCode::FORBIDDEN);

        // 4. WebAuthn=false when require_webauthn_for_approval=true -> 403.
        let no_webauthn_card = sign_approval_decision(
            &approver_key,
            &aid1,
            "monarr-bt.local",
            "tok-hitl-op-1",
            &expected_sha1,
            "approve",
            "approver@muddle.example",
            None,
            300,
            false,
        )
        .unwrap();
        let resp_no_wa = client
            .post(format!("{base_url}/api/v1/capmail/approvals/decision"))
            .json(&no_webauthn_card)
            .send()
            .await
            .unwrap();
        assert_eq!(resp_no_wa.status(), reqwest::StatusCode::FORBIDDEN);

        // 5. Wrong args_sha256 -> 400 approval_args_mismatch.
        let wrong_sha_card = sign_approval_decision(
            &approver_key,
            &aid1,
            "monarr-bt.local",
            "tok-hitl-op-1",
            "0000000000000000000000000000000000000000000000000000000000000000",
            "approve",
            "approver@muddle.example",
            None,
            300,
            true,
        )
        .unwrap();
        let resp_bad_sha = client
            .post(format!("{base_url}/api/v1/capmail/approvals/decision"))
            .json(&wrong_sha_card)
            .send()
            .await
            .unwrap();
        assert_eq!(resp_bad_sha.status(), reqwest::StatusCode::BAD_REQUEST);
        let bad_sha_body: Value = resp_bad_sha.json().await.unwrap();
        assert_eq!(bad_sha_body["error"], "approval_args_mismatch");

        // 6. Wrong requesting_token_id -> 403.
        let wrong_tok_card = sign_approval_decision(
            &approver_key,
            &aid1,
            "monarr-bt.local",
            "tok-someone-else",
            &expected_sha1,
            "approve",
            "approver@muddle.example",
            None,
            300,
            true,
        )
        .unwrap();
        let resp_bad_tok = client
            .post(format!("{base_url}/api/v1/capmail/approvals/decision"))
            .json(&wrong_tok_card)
            .send()
            .await
            .unwrap();
        assert_eq!(resp_bad_tok.status(), reqwest::StatusCode::FORBIDDEN);

        // 7. Valid approve decision -> 200 OK; replay -> 409 Conflict approval_already_consumed.
        let valid_approve = sign_approval_decision(
            &approver_key,
            &aid1,
            "monarr-bt.local",
            "tok-hitl-op-1",
            &expected_sha1,
            "approve",
            "approver@muddle.example",
            Some("Verified single torrent remove".into()),
            300,
            true,
        )
        .unwrap();
        let resp_ok = client
            .post(format!("{base_url}/api/v1/capmail/approvals/decision"))
            .json(&valid_approve)
            .send()
            .await
            .unwrap();
        assert_eq!(resp_ok.status(), reqwest::StatusCode::OK);

        let replay_409 = client
            .post(format!("{base_url}/api/v1/capmail/approvals/decision"))
            .json(&valid_approve)
            .send()
            .await
            .unwrap();
        assert_eq!(replay_409.status(), reqwest::StatusCode::CONFLICT);
        let replay_body: Value = replay_409.json().await.unwrap();
        assert_eq!(replay_body["error"], "approval_already_consumed");

        // 8. Different args (force_delete) do NOT consume approval; identical args DO execute & consume.
        let modified_call: Value = client
            .post(format!("{base_url}/mcp"))
            .bearer_auth(&op_tok)
            .json(&json!({
                "jsonrpc": "2.0", "id": 2, "method": "tools/call",
                "params": {
                    "name": "monarr_transfer_control",
                    "arguments": {
                        "info_hash": t1.info_hash,
                        "action": "remove",
                        "delete_policy": "force_delete"
                    }
                }
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(
            modified_call["result"]["structuredContent"]["remote_approval_required"],
            true
        );
        assert_eq!(control.list_transfers().await.unwrap().len(), 2);

        let approved_exec: Value = client
            .post(format!("{base_url}/mcp"))
            .bearer_auth(&op_tok)
            .json(&json!({
                "jsonrpc": "2.0", "id": 3, "method": "tools/call",
                "params": { "name": "monarr_transfer_control", "arguments": rm_args_1 }
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(approved_exec["result"]["isError"], false);
        assert_eq!(approved_exec["result"]["structuredContent"]["ok"], true);
        assert_eq!(control.list_transfers().await.unwrap().len(), 1);

        // 9. Inline approval_decision in req.args executes once and rejects replay.
        let rm_args_2 = json!({
            "info_hash": t2.info_hash,
            "action": "remove",
            "delete_policy": "torrent_only"
        });
        let sha2 = canonical_args_sha256("monarr_transfer_control", &rm_args_2);
        let pending_2: Value = client
            .post(format!("{base_url}/mcp"))
            .bearer_auth(&op_tok)
            .json(&json!({
                "jsonrpc": "2.0", "id": 4, "method": "tools/call",
                "params": { "name": "monarr_transfer_control", "arguments": rm_args_2 }
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let aid2 = pending_2["result"]["structuredContent"]["approval_id"]
            .as_str()
            .unwrap()
            .to_string();
        let inline_card = sign_approval_decision(
            &approver_key,
            &aid2,
            "monarr-bt.local",
            "tok-hitl-op-1",
            &sha2,
            "approve",
            "approver@muddle.example",
            None,
            300,
            true,
        )
        .unwrap();
        let inline_exec: Value = client
            .post(format!("{base_url}/mcp"))
            .bearer_auth(&op_tok)
            .json(&json!({
                "jsonrpc": "2.0", "id": 5, "method": "tools/call",
                "params": {
                    "name": "monarr_transfer_control",
                    "arguments": {
                        "info_hash": t2.info_hash,
                        "action": "remove",
                        "delete_policy": "torrent_only",
                        "approval_decision": inline_card
                    }
                }
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(inline_exec["result"]["isError"], false);
        assert_eq!(control.list_transfers().await.unwrap().len(), 0);

        let inline_replay: Value = client
            .post(format!("{base_url}/mcp"))
            .bearer_auth(&op_tok)
            .json(&json!({
                "jsonrpc": "2.0", "id": 6, "method": "tools/call",
                "params": {
                    "name": "monarr_transfer_control",
                    "arguments": {
                        "info_hash": t2.info_hash,
                        "action": "remove",
                        "delete_policy": "torrent_only",
                        "approval_decision": inline_card
                    }
                }
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(inline_replay["result"]["isError"], true);

        // 10. deny leaves token usable for reads; deny_and_revoke immediately revokes token!
        let ban_args = json!({ "peers": ["203.0.113.5:6881"] });
        let ban_sha = canonical_args_sha256("monarr_bt_peers_ban", &ban_args);
        let ban_pending: Value = client
            .post(format!("{base_url}/mcp"))
            .bearer_auth(&op_tok)
            .json(&json!({
                "jsonrpc": "2.0", "id": 7, "method": "tools/call",
                "params": { "name": "monarr_bt_peers_ban", "arguments": ban_args }
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let aid_deny = ban_pending["result"]["structuredContent"]["approval_id"]
            .as_str()
            .unwrap()
            .to_string();
        let deny_card = sign_approval_decision(
            &approver_key,
            &aid_deny,
            "monarr-bt.local",
            "tok-hitl-op-1",
            &ban_sha,
            "deny",
            "approver@muddle.example",
            None,
            300,
            true,
        )
        .unwrap();
        let deny_resp = client
            .post(format!("{base_url}/api/v1/capmail/approvals/decision"))
            .json(&deny_card)
            .send()
            .await
            .unwrap();
        assert_eq!(deny_resp.status(), reqwest::StatusCode::OK);

        // Token still reads status after plain deny.
        let still_ok = client
            .get(format!("{base_url}/api/v1/capmail/status"))
            .bearer_auth(&op_tok)
            .send()
            .await
            .unwrap();
        assert_eq!(still_ok.status(), reqwest::StatusCode::OK);

        // New pending request -> deny_and_revoke revokes tok-hitl-op-1 immediately!
        let ban_pending_2: Value = client
            .post(format!("{base_url}/mcp"))
            .bearer_auth(&op_tok)
            .json(&json!({
                "jsonrpc": "2.0", "id": 8, "method": "tools/call",
                "params": { "name": "monarr_bt_peers_ban", "arguments": ban_args }
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let aid_revoke = ban_pending_2["result"]["structuredContent"]["approval_id"]
            .as_str()
            .unwrap()
            .to_string();
        let deny_revoke_card = sign_approval_decision(
            &approver_key,
            &aid_revoke,
            "monarr-bt.local",
            "tok-hitl-op-1",
            &ban_sha,
            "deny_and_revoke",
            "approver@muddle.example",
            Some("compromised agent".into()),
            300,
            true,
        )
        .unwrap();
        let dr_resp = client
            .post(format!("{base_url}/api/v1/capmail/approvals/decision"))
            .json(&deny_revoke_card)
            .send()
            .await
            .unwrap();
        assert_eq!(dr_resp.status(), reqwest::StatusCode::OK);
        let dr_json: Value = dr_resp.json().await.unwrap();
        assert_eq!(dr_json["token_revoked"], true);

        let after_revoke = client
            .post(format!("{base_url}/mcp"))
            .bearer_auth(&op_tok)
            .json(&json!({
                "jsonrpc": "2.0", "id": 9, "method": "tools/call",
                "params": { "name": "monarr_status", "arguments": {} }
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(after_revoke.status(), reqwest::StatusCode::UNAUTHORIZED);
        let after_json: Value = after_revoke.json().await.unwrap();
        assert_eq!(after_json["error"], "capability_revoked");

        // 11. Remote HITL Pending preview, PendingApprovalRecord in SQLite, and SemanticCard::A2aApprovalRequest
        //     must all redact non-URL JSON secrets & slashless proxy credentials and strip bidi/Unicode-Tag chars.
        let admin_claims = build_preset_claims(PresetClaimOptions {
            preset: CapabilityPreset::Operator,
            token_id: "tok-hitl-admin-1".into(),
            parent_token_id: None,
            issuer_domain: cfg.capmail.node_domain.clone(),
            subject: "admin@muddle.example".into(),
            ttl_secs: 600,
            override_tools: None,
            override_http_scopes: None,
            override_download_roots: None,
            override_allow_destructive: Some(true),
            require_remote_hitl: true,
        })
        .unwrap();
        let admin_tok = encode_cap_token(&mint_capability(&key, admin_claims).unwrap()).unwrap();
        let patch_tok_val = format!("tok_{}_{}", "hitl", 999);
        let patch_pending: Value = client
            .post(format!("{base_url}/mcp"))
            .bearer_auth(&admin_tok)
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 10,
                "method": "tools/call",
                "params": {
                    "name": "monarr_config_patch",
                    "arguments": {
                        "patch": {
                            "mcp": { "auth_token": patch_tok_val },
                            "bt": { "proxy_url": "socks5h:alice:pw_hitl_999@127.0.0.1:1080" },
                            "daemon": { "blocked_trackers": ["evil\u{202E}\u{E0001}.example"] }
                        }
                    }
                }
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(patch_pending["result"]["isError"], false);
        assert_eq!(
            patch_pending["result"]["structuredContent"]["remote_approval_required"],
            true
        );
        assert_eq!(
            patch_pending["result"]["structuredContent"]["untrusted_external_data"],
            true
        );
        assert!(patch_pending["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .starts_with("[UNTRUSTED EXTERNAL DATA"));
        let patch_pending_s = patch_pending.to_string();
        for forbidden in [
            patch_tok_val.as_str(),
            "pw_hitl_999",
            "alice",
            "\u{202E}",
            "\u{E0001}",
        ] {
            assert!(
                !patch_pending_s.contains(forbidden),
                "Pending HITL payload leaked {forbidden:?}: {patch_pending_s}"
            );
        }
        let aid_patch = patch_pending["result"]["structuredContent"]["approval_id"]
            .as_str()
            .unwrap()
            .to_string();
        let rec_val = control
            .db
            .get_kv(&format!("capmail:approval:{aid_patch}"))
            .await
            .unwrap()
            .expect("pending approval record stored in SQLite");
        let rec_s = rec_val.to_string();
        for forbidden in [
            patch_tok_val.as_str(),
            "pw_hitl_999",
            "alice",
            "\u{202E}",
            "\u{E0001}",
        ] {
            assert!(
                !rec_s.contains(forbidden),
                "PendingApprovalRecord leaked {forbidden:?}: {rec_s}"
            );
        }
        {
            let cards = muddle_state.delivered_cards.lock().await;
            let delivered_summary = cards
                .iter()
                .find_map(|(_, c)| match c {
                    SemanticCard::A2aApprovalRequest {
                        task_id, summary, ..
                    } if task_id == &aid_patch => Some(summary.clone()),
                    _ => None,
                })
                .expect("expected A2aApprovalRequest card for config_patch");
            for forbidden in [
                patch_tok_val.as_str(),
                "pw_hitl_999",
                "alice",
                "\u{202E}",
                "\u{E0001}",
            ] {
                assert!(
                    !delivered_summary.contains(forbidden),
                    "A2aApprovalRequest leaked {forbidden:?}: {delivered_summary}"
                );
            }
        }

        server_task.abort();
        muddle_task.abort();
    }

    #[tokio::test]
    async fn capmail_config_patch_refuses_security_weakening_and_preserves_secrets() {
        use monarr_capmail::{mint_mail_capability, CapabilityClaims, DaemonEd25519Key};

        let tmp = TempDirGuard::new("capmail-patch");
        let approver_key = DaemonEd25519Key::generate().unwrap();
        let mail_cap = mint_mail_capability(
            &approver_key,
            CapabilityClaims {
                token_id: "mail-secret-99".into(),
                parent_mcp_token_id: None,
                issuer: "muddle.example".into(),
                recipient_mailbox: "ops@muddle.example".into(),
                subject: "monarr-bt@monarr-bt.local".into(),
                on_behalf_of: None,
                allowed_cards: vec!["markdown".into()],
                max_amount_usd: None,
                expires_at: Utc::now() + ChronoDuration::hours(1),
                renewable: false,
                max_renew_until: None,
            },
        )
        .unwrap();
        let secret_cap_json = serde_json::to_string(&mail_cap).unwrap();

        let mut trusted_approvers = BTreeMap::new();
        trusted_approvers.insert("approver@example.com".into(), approver_key.public_key_b64());
        let cap_cfg = crate::config::CapMailConfig {
            enabled: true,
            muddle_base_url: Some("https://mail.example.com".into()),
            muddle_server_pubkey_b64: Some(approver_key.public_key_b64()),
            muddle_capability_token_json: Some(SecretString::new(secret_cap_json.clone())),
            trusted_approvers,
            require_remote_approval_for_destructive: true,
            require_webauthn_for_approval: true,
            allow_private_endpoints: false,
            ..Default::default()
        };

        let (control, _mcp, capmail, _cfg, _router) =
            build_capmail_test_harness(&tmp, Some(&generate_hex_token_32()), cap_cfg).await;

        for bad_patch in [
            json!({ "capmail": { "enabled": false } }),
            json!({ "capmail": { "trusted_approvers": {} } }),
            json!({ "capmail": { "trusted_approvers": { "attacker@evil.example": approver_key.public_key_b64() } } }),
            json!({ "capmail": { "muddle_capability_token_json": null } }),
            json!({ "capmail": { "muddle_capability_token_json": "guess-probe" } }),
            json!({ "capmail": { "muddle_capability_token_json": secret_cap_json.clone() } }),
            json!({ "capmail": { "muddle_server_pubkey_b64": null } }),
            json!({ "capmail": { "muddle_server_pubkey_b64": "bad" } }),
            json!({ "capmail": { "muddle_base_url": null } }),
            json!({ "capmail": { "muddle_base_url": "https://attacker.example" } }),
            json!({ "capmail": { "require_remote_approval_for_destructive": false } }),
            json!({ "capmail": { "require_webauthn_for_approval": false } }),
            json!({ "capmail": { "allow_private_endpoints": true } }),
            json!({ "capmail": { "max_outbound_pow_bits": 25 } }),
        ] {
            assert!(
                control.patch_config(bad_patch.clone()).await.is_err(),
                "patch_config must reject weakening patch {bad_patch}"
            );
        }

        // Safe non-weakening patch succeeds, redacts muddle_capability_token_json, and syncs live CapMailRuntime config.
        let patched = control
            .patch_config(json!({
                "capmail": {
                    "muddle_capability_token_json": "[REDACTED]",
                    "alert_cooldown_secs": 42
                }
            }))
            .await
            .expect("non-weakening patch succeeds");
        assert_eq!(patched["capmail"]["alert_cooldown_secs"], 42);
        assert_eq!(
            patched["capmail"]["muddle_capability_token_json"],
            "[REDACTED]"
        );
        assert!(!patched.to_string().contains("mail-secret-99"));
        assert_eq!(capmail.config_snapshot().alert_cooldown_secs, 42);
        assert_eq!(
            control
                .config
                .read()
                .await
                .capmail
                .muddle_capability_token_json
                .as_ref()
                .map(SecretString::expose_secret),
            Some(secret_cap_json.as_str())
        );
    }

    #[tokio::test]
    async fn capmail_eventbus_alert_bridge_redacts_secrets_and_enforces_cooldown() {
        use monarr_core::{ModuleId, ModuleState, MonarrEvent, TransferBackendKind};

        let tmp = TempDirGuard::new("capmail-alerts");
        let (muddle_state, muddle_url, muddle_task) =
            spawn_mock_muddle_server("muddle.example").await;

        let cap_cfg = crate::config::CapMailConfig {
            enabled: true,
            muddle_base_url: Some(muddle_url),
            muddle_server_pubkey_b64: Some(muddle_state.key.public_key_b64()),
            alert_recipient: Some("ops@muddle.example".into()),
            alert_cooldown_secs: 60,
            allow_private_endpoints: true,
            ..Default::default()
        };

        let (control, _mcp, capmail, _cfg, _router) =
            build_capmail_test_harness(&tmp, Some(&generate_hex_token_32()), cap_cfg).await;

        let cancel = CancellationToken::new();
        let bridge_handle =
            capmail.spawn_event_alert_bridge(control.events.subscribe(), cancel.clone());

        // 1. Actionable ReleaseBlocklisted with embedded credentials & passkey gets redacted and sent.
        control.events.publish(MonarrEvent::ReleaseBlocklisted {
            info_hash: "deadbeef01".into(),
            catalog_item_id: Some("cat-1".into()),
            release_title: "Show.S01E01".into(),
            reason: "tracker https://user:sekretpw@bad.tracker/0123456789abcdef0123456789abcdef/announce?passkey=supersecret999 rejected".into(),
            at: Utc::now(),
        });

        // Wait up to 3s for async PoW + HTTP delivery.
        for _ in 0..60 {
            if !muddle_state.delivered_cards.lock().await.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(muddle_state.delivered_cards.lock().await.len(), 1);

        // 2. Duplicate ReleaseBlocklisted for same info_hash within cooldown is suppressed; non-error ModuleStateChanged is ignored.
        control.events.publish(MonarrEvent::ReleaseBlocklisted {
            info_hash: "deadbeef01".into(),
            catalog_item_id: None,
            release_title: "Show.S01E01".into(),
            reason: "duplicate".into(),
            at: Utc::now(),
        });
        control.events.publish(MonarrEvent::ModuleStateChanged {
            module: ModuleId::BtNative,
            state: ModuleState::Running,
            detail: Some("healthy".into()),
            at: Utc::now(),
        });
        // Different event_kind (GuardianAction), TransferCompleted, and error ModuleStateChanged should deliver.
        control.events.publish(MonarrEvent::GuardianAction {
            info_hash: "deadbeef01".into(),
            action: "pause".into(),
            dry_run: false,
            reason: "https://tracker.test/announce?authkey=sekretauth".into(),
            at: Utc::now(),
        });
        control.events.publish(MonarrEvent::TransferCompleted {
            info_hash: "cafebabe02".into(),
            name: "Linux.ISO".into(),
            backend: TransferBackendKind::NativeBt,
            save_path: PathBuf::from("/downloads/Linux.ISO"),
            at: Utc::now(),
        });
        control.events.publish(MonarrEvent::ModuleStateChanged {
            module: ModuleId::BtNative,
            state: ModuleState::Failed,
            detail: Some("bind failed".into()),
            at: Utc::now(),
        });

        for _ in 0..80 {
            if muddle_state.delivered_cards.lock().await.len() >= 4 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        let cards = muddle_state.delivered_cards.lock().await;
        assert_eq!(cards.len(), 4);
        let serialized_cards = serde_json::to_string(&*cards).unwrap();
        assert!(!serialized_cards.contains("supersecret999"));
        assert!(!serialized_cards.contains("sekretpw"));
        assert!(!serialized_cards.contains("sekretauth"));
        assert!(!serialized_cards.contains("0123456789abcdef0123456789abcdef"));

        let snap = capmail.status_snapshot().await;
        assert_eq!(snap.counters.alerts_sent, 4);
        assert_eq!(snap.counters.alerts_suppressed_cooldown, 1);
        assert_eq!(snap.last_alert_ok, Some(true));
        assert!(snap.last_alert_at.is_some());

        cancel.cancel();
        let _ = bridge_handle.await;
        muddle_task.abort();
    }

    #[tokio::test]
    async fn capmail_cli_identity_mint_attenuate_probe_and_revoke_end_to_end() {
        let tmp = TempDirGuard::new("capmail-cli");
        let (muddle_state, muddle_url, muddle_task) =
            spawn_mock_muddle_server("muddle.example").await;

        let data_dir = tmp.path.join("data");
        let dl_dir = tmp.path.join("downloads");
        let resume_dir = tmp.path.join("resume");
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::create_dir_all(&dl_dir).unwrap();
        std::fs::create_dir_all(&resume_dir).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let http_addr = listener.local_addr().unwrap();
        let base_url = format!("http://{http_addr}");

        let token = generate_hex_token_32();
        let cfg_path = tmp.path.join("monarr-bt.toml");
        let toml_raw = format!(
            r#"
[daemon]
deployment_mode = "remote"
data_dir = "{}"
download_roots = ["{}"]
http_bind = "{}"

[bt]
listen_addr = "127.0.0.1:0"
download_dir = "{}"
resume_dir = "{}"

[mcp]
auth_token = "{}"

[capmail]
enabled = true
node_domain = "monarr-bt.local"
muddle_base_url = "{}"
muddle_server_pubkey_b64 = "{}"
allow_private_endpoints = true
"#,
            data_dir.display(),
            dl_dir.display(),
            http_addr,
            dl_dir.display(),
            resume_dir.display(),
            token,
            muddle_url,
            muddle_state.key.public_key_b64(),
        );
        std::fs::write(&cfg_path, toml_raw).unwrap();

        // 1. CLI parser accepts all 5 capmail subcommands cleanly.
        assert!(Cli::try_parse_from(["monarr-bt", "capmail", "identity"]).is_ok());
        assert!(Cli::try_parse_from([
            "monarr-bt",
            "capmail",
            "mint",
            "--preset",
            "cross-seed",
            "--subject",
            "cs@local"
        ])
        .is_ok());
        assert!(Cli::try_parse_from([
            "monarr-bt",
            "capmail",
            "attenuate",
            "--token",
            "cap1.abc",
            "--deny-destructive"
        ])
        .is_ok());
        assert!(
            Cli::try_parse_from(["monarr-bt", "capmail", "revoke", "tok-1", "--offline"]).is_ok()
        );
        assert!(Cli::try_parse_from([
            "monarr-bt",
            "capmail",
            "probe",
            "--domain",
            "muddle.example"
        ])
        .is_ok());

        // 2. identity -> mint (4 presets) -> attenuate -> probe (while DB is closed).
        let id1 = execute_capmail_identity(&cfg_path).expect("identity succeeds");
        let id2 = execute_capmail_identity(&cfg_path).expect("identity reloads");
        assert_eq!(id1["public_key_b64"], id2["public_key_b64"]);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(data_dir.join(".capmail.key"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }

        for preset in [
            CapabilityPreset::ReadOnly,
            CapabilityPreset::Arr,
            CapabilityPreset::CrossSeed,
            CapabilityPreset::Operator,
        ] {
            let minted = execute_capmail_mint(
                &cfg_path,
                preset,
                "agent@muddle.example",
                None,
                None,
                600,
                vec![],
                vec![],
                vec![],
                None,
                false,
            )
            .expect("mint succeeds");
            assert!(minted["token"].as_str().unwrap().starts_with("cap1."));
        }

        let op_minted = execute_capmail_mint(
            &cfg_path,
            CapabilityPreset::Operator,
            "agent@muddle.example",
            Some("tok-cli-rev-1"),
            None,
            600,
            vec![],
            vec![],
            vec![],
            None,
            false,
        )
        .unwrap();
        let op_tok = op_minted["token"].as_str().unwrap().to_string();

        let attenuated = execute_capmail_attenuate(
            &cfg_path,
            &op_tok,
            vec!["monarr_status".into()],
            vec!["read".into(), "mcp".into()],
            vec![],
            true,
            true,
            Some(300),
        )
        .expect("attenuate succeeds");
        assert_eq!(attenuated["attenuation_count"], 1);
        assert_eq!(attenuated["effective_scope"]["allow_destructive"], false);
        assert_eq!(attenuated["effective_scope"]["require_remote_hitl"], true);
        let att_tok = attenuated["token"].as_str().unwrap().to_string();

        let probed = execute_capmail_probe(&cfg_path, Some("muddle.example"), None, None, false)
            .await
            .expect("probe succeeds");
        assert_eq!(probed["domain"], "muddle.example");
        assert_eq!(
            probed["identity_pubkey_b64"],
            muddle_state.key.public_key_b64()
        );

        // 3. Boot daemon holding EXCLUSIVE SQLite lock and run online CLI revoke over HTTP.
        let bundle = boot_standalone_bundle(&cfg_path, None).await.unwrap();
        let router = build_router(
            HttpState::new(
                Arc::clone(&bundle.control),
                Arc::clone(&bundle.mcp),
                Arc::clone(&bundle.capmail),
                Some(cfg_path.clone()),
            ),
            &bundle.cfg,
        );
        let serve_task = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });

        // While daemon holds EXCLUSIVE DB lock, --offline must refuse cleanly; online revoke succeeds!
        assert!(
            execute_capmail_revoke("tok-cli-rev-1", &cfg_path, None, None, true)
                .await
                .is_err()
        );

        let online_rev = execute_capmail_revoke(
            "tok-cli-rev-1",
            &cfg_path,
            Some(&base_url),
            Some("cli-test"),
            false,
        )
        .await
        .expect("online revoke over HTTP succeeds");
        assert_eq!(online_rev["ok"], true);

        let http_client = reqwest::Client::builder().no_proxy().build().unwrap();
        let denied_after = http_client
            .post(format!("{base_url}/mcp"))
            .bearer_auth(&att_tok)
            .json(&json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": { "name": "monarr_status", "arguments": {} } }))
            .send()
            .await
            .unwrap();
        assert_eq!(denied_after.status(), reqwest::StatusCode::UNAUTHORIZED);

        serve_task.abort();
        shutdown_standalone_bundle(&bundle).await;
        drop(bundle);

        // 4. After daemon shuts down and releases EXCLUSIVE DB lock, --offline revoke succeeds.
        let offline_rev = execute_capmail_revoke(
            "tok-offline-2",
            &cfg_path,
            None,
            Some("offline-rotation"),
            true,
        )
        .await
        .expect("offline revoke succeeds when daemon is stopped");
        assert_eq!(offline_rev["ok"], true);
        assert_eq!(offline_rev["mode"], "offline_db");

        // Re-booting loads the offline revocation into InMemoryRevocationChecker.
        let bundle2 = boot_standalone_bundle(&cfg_path, None).await.unwrap();
        let snap2 = bundle2.capmail.status_snapshot().await;
        assert_eq!(snap2.revoked_tokens_count, 2);
        let err = bundle2
            .capmail
            .verify_bearer_capability(
                &encode_cap_token(
                    &mint_capability(
                        &load_or_create_key_0600(
                            &cfg_path.parent().unwrap().join("data/.capmail.key"),
                        )
                        .unwrap(),
                        build_preset_claims(PresetClaimOptions {
                            preset: CapabilityPreset::ReadOnly,
                            token_id: "tok-offline-2".into(),
                            parent_token_id: None,
                            issuer_domain: "monarr-bt.local".into(),
                            subject: "s@local".into(),
                            ttl_secs: 300,
                            override_tools: None,
                            override_http_scopes: None,
                            override_download_roots: None,
                            override_allow_destructive: None,
                            require_remote_hitl: false,
                        })
                        .unwrap(),
                    )
                    .unwrap(),
                )
                .unwrap(),
                Some("mcp"),
            )
            .await
            .unwrap_err();
        assert_eq!(err.code(), "capability_revoked");
        shutdown_standalone_bundle(&bundle2).await;

        muddle_task.abort();
    }

    #[tokio::test]
    async fn capmail_status_metrics_doctor_example_toml_and_disabled_fail_closed() {
        use monarr_capmail::{
            mint_mail_capability, sign_approval_decision, CapabilityClaims, DaemonEd25519Key,
        };

        // 1. Verify deploy/monarr-bt/monarr-bt.example.toml parses & validates cleanly.
        let example_path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../deploy/monarr-bt/monarr-bt.example.toml");
        let example_cfg = StandaloneBtConfig::load(&example_path)
            .expect("deploy/monarr-bt/monarr-bt.example.toml must parse and validate");
        assert!(!example_cfg.capmail.enabled);

        // 2. When local (capmail inactive), no .capmail.key is created, capmail HTTP routes return 404,
        // cap1 bearer auth returns 403 capmail_disabled, config_patch blocks deployment_mode changes,
        // and CLI capmail commands refuse local configs fail-closed.
        let tmp = TempDirGuard::new("capmail-disabled");
        let flat_tok = generate_hex_token_32();
        let (control, _mcp, router) = build_test_harness(&tmp, Some(&flat_tok)).await;
        assert!(
            !tmp.path.join("data/.capmail.key").exists(),
            "local install must never create .capmail.key on disk"
        );
        assert!(
            control
                .patch_config(json!({ "daemon": { "deployment_mode": "remote" } }))
                .await
                .is_err(),
            "patch_config must reject flipping daemon.deployment_mode"
        );

        let local_toml_path = tmp.path.join("local-monarr-bt.toml");
        std::fs::write(
            &local_toml_path,
            render_annotated_example_toml_with_topology(
                &flat_tok,
                &tmp.path.join("data"),
                false,
                "",
                false,
            ),
        )
        .unwrap();
        assert!(
            execute_capmail_identity(&local_toml_path).is_err(),
            "capmail identity CLI must reject local deployment_mode configs"
        );
        assert!(
            execute_capmail_mint(
                &local_toml_path,
                CapabilityPreset::ReadOnly,
                "agent@local",
                None,
                None,
                300,
                vec![],
                vec![],
                vec![],
                None,
                false,
            )
            .is_err(),
            "capmail mint CLI must reject local deployment_mode configs"
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        let key = DaemonEd25519Key::generate().unwrap();
        let cap_claims = build_preset_claims(PresetClaimOptions {
            preset: CapabilityPreset::Operator,
            token_id: "tok-disabled-1".into(),
            parent_token_id: None,
            issuer_domain: "monarr-bt.local".into(),
            subject: "op@local".into(),
            ttl_secs: 300,
            override_tools: None,
            override_http_scopes: None,
            override_download_roots: None,
            override_allow_destructive: None,
            require_remote_hitl: true,
        })
        .unwrap();
        let cap_tok = encode_cap_token(&mint_capability(&key, cap_claims).unwrap()).unwrap();

        let denied_when_disabled = client
            .post(format!("{base_url}/mcp"))
            .bearer_auth(&cap_tok)
            .json(&json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }))
            .send()
            .await
            .unwrap();
        assert_eq!(
            denied_when_disabled.status(),
            reqwest::StatusCode::FORBIDDEN
        );
        let denied_body: Value = denied_when_disabled.json().await.unwrap();
        assert_eq!(denied_body["error"], "capmail_disabled");

        let decision_card = sign_approval_decision(
            &key,
            "apr-none",
            "monarr-bt.local",
            "tok-disabled-1",
            "0000000000000000000000000000000000000000000000000000000000000000",
            "approve",
            "approver@example.com",
            None,
            300,
            true,
        )
        .unwrap();
        let dec_disabled = client
            .post(format!("{base_url}/api/v1/capmail/approvals/decision"))
            .json(&decision_card)
            .send()
            .await
            .unwrap();
        assert_eq!(dec_disabled.status(), reqwest::StatusCode::NOT_FOUND);

        let status_cap_route = client
            .get(format!("{base_url}/api/v1/capmail/status"))
            .bearer_auth(&flat_tok)
            .send()
            .await
            .unwrap();
        assert_eq!(status_cap_route.status(), reqwest::StatusCode::NOT_FOUND);

        let revoke_cap_route = client
            .post(format!("{base_url}/api/v1/capmail/revoke"))
            .bearer_auth(&flat_tok)
            .json(&json!({ "token_id": "tok-disabled-1" }))
            .send()
            .await
            .unwrap();
        assert_eq!(revoke_cap_route.status(), reqwest::StatusCode::NOT_FOUND);

        let st_local = get_authed_json(&format!("{base_url}/api/v1/status"), Some(&flat_tok))
            .await
            .unwrap();
        assert_eq!(st_local["deployment_mode"], "local");
        assert_eq!(st_local["capmail"]["enabled"], false);
        assert!(
            !tmp.path.join("data/.capmail.key").exists(),
            "local install status/doctor must not create .capmail.key"
        );

        // 3. Doctor, status, and metrics reflect CAPMail key permissions and zero leaked secrets.
        let doctor = get_authed_json(&format!("{base_url}/api/v1/doctor"), Some(&flat_tok))
            .await
            .unwrap();
        let checks = doctor["checks"].as_array().unwrap();
        assert!(checks
            .iter()
            .any(|c| c["name"] == "capmail_key_permissions" && c["status"] == "ok"));
        assert!(checks
            .iter()
            .any(|c| c["name"] == "capmail_boundary" && c["status"] == "ok"));

        server_task.abort();

        // 4. Enabled capmail status/metrics never leak muddle_capability_token_json.
        let tmp2 = TempDirGuard::new("capmail-metrics");
        let mail_key = DaemonEd25519Key::generate().unwrap();
        let mail_cap = mint_mail_capability(
            &mail_key,
            CapabilityClaims {
                token_id: "super-secret-mail-cap-id".into(),
                parent_mcp_token_id: None,
                issuer: "muddle.example".into(),
                recipient_mailbox: "ops@muddle.example".into(),
                subject: "monarr-bt@monarr-bt.local".into(),
                on_behalf_of: None,
                allowed_cards: vec!["markdown".into()],
                max_amount_usd: None,
                expires_at: Utc::now() + ChronoDuration::hours(1),
                renewable: false,
                max_renew_until: None,
            },
        )
        .unwrap();
        let cap_cfg = crate::config::CapMailConfig {
            enabled: true,
            muddle_capability_token_json: Some(SecretString::new(
                serde_json::to_string(&mail_cap).unwrap(),
            )),
            ..Default::default()
        };
        let (_c2, _m2, _cap2, _cfg2, router2) =
            build_capmail_test_harness(&tmp2, Some(&flat_tok), cap_cfg).await;
        let l2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let b2 = format!("http://{}", l2.local_addr().unwrap());
        let s2 = tokio::spawn(async move {
            let _ = axum::serve(l2, router2).await;
        });

        let st_json = get_authed_json(&format!("{b2}/api/v1/status"), Some(&flat_tok))
            .await
            .unwrap();
        assert_eq!(st_json["capmail"]["enabled"], true);
        assert_eq!(st_json["capmail"]["muddle_capability_configured"], true);
        assert!(!st_json.to_string().contains("super-secret-mail-cap-id"));

        let metrics = client
            .get(format!("{b2}/metrics"))
            .bearer_auth(&flat_tok)
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(metrics.contains("monarr_bt_capmail_enabled 1"));
        assert!(metrics.contains("monarr_bt_capmail_auth_denials_total"));
        assert!(!metrics.contains("super-secret-mail-cap-id"));
        assert!(!metrics.contains(&flat_tok));

        s2.abort();
    }

    #[cfg(not(feature = "bt-public-bench"))]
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
                "[2001:db8::1]:notaport".to_string(),
                "2001:db8::1".to_string(),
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
        let canon_sub_dl = std::fs::canonicalize(&sub_dl).unwrap_or_else(|_| sub_dl.clone());
        assert!(
            ok_added.save_path.starts_with(&canon_sub_dl),
            "expected save_path {} to be under patched download_dir {}",
            ok_added.save_path.display(),
            canon_sub_dl.display()
        );

        let tune_err = control
            .tune_transfer(&ok_added.info_hash, json!({ "category": "evil_cat" }))
            .await
            .unwrap_err();
        assert!(matches!(tune_err, MonarrError::Policy(_)));
    }

    #[cfg(not(feature = "bt-public-bench"))]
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
        let doc_bad_proxy_s = doc_bad_proxy.to_string();
        assert!(
            !doc_bad_proxy_s.contains("pw99") && !doc_bad_proxy_s.contains("alice"),
            "doctor network_kill_switch leaked slashless proxy credentials: {doc_bad_proxy_s}"
        );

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
        let (_client_in_tx, server_in_rx) = tokio::io::duplex(4096);
        let (server_out_tx, _client_out_rx) = tokio::io::duplex(4096);
        let mcp_res = tokio::time::timeout(
            Duration::from_secs(2),
            run_mcp_stdio_streams_until_shutdown(
                Arc::clone(&bundle.mcp),
                BufReader::new(server_in_rx),
                server_out_tx,
                async {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                },
            ),
        )
        .await
        .expect("MCP stdio shutdown must complete promptly without waiting for stdin EOF");
        assert!(mcp_res.is_ok());
        shutdown_standalone_bundle(&bundle).await;
    }

    #[cfg(not(feature = "bt-public-bench"))]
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

    #[cfg(feature = "bt-public-bench")]
    #[tokio::test]
    async fn bt_public_bench_soak_mode_allows_public_and_quarantines_private_torrents() {
        let tmp = TempDirGuard::new("pub-bench-soak");
        let token = generate_hex_token_32();
        let data_dir = tmp.path.join("data");
        let dl_dir = tmp.path.join("downloads");
        let resume_dir = tmp.path.join("resume");
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::create_dir_all(&dl_dir).unwrap();
        std::fs::create_dir_all(&resume_dir).unwrap();

        let raw_cfg = format!(
            "[daemon]\ndata_dir = \"{}\"\ndownload_roots = [\"{}\"]\ndeployment_mode = \"local\"\nrequire_private_torrents = false\n\n[bt]\nlisten_addr = \"127.0.0.1:0\"\ndownload_dir = \"{}\"\nresume_dir = \"{}\"\nprivate_tracker_mode = \"public_allowed\"\nrequire_private_torrents = false\nenable_dht_public = true\nenable_pex_public = true\nenable_lsd_public = false\nenable_webseeds_public = true\n\n[mcp]\nauth_token = \"{token}\"\n\n[capmail]\nenabled = false\n",
            data_dir.display(),
            dl_dir.display(),
            dl_dir.display(),
            resume_dir.display(),
        );
        let cfg = StandaloneBtConfig::from_toml_str(&raw_cfg)
            .expect("bt-public-bench soak config loads and validates");
        let cfg_path = tmp.path.join("monarr-bt.toml");
        std::fs::write(&cfg_path, &raw_cfg).unwrap();

        let db = Database::open(&cfg.db_path()).expect("open db");
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let cancel = CancellationToken::new();
        let control =
            StandaloneBtControlPlane::new(cfg.clone(), db.clone(), storage, events, cancel)
                .await
                .expect("build local soak control plane");
        let capmail = CapMailRuntime::new(
            Arc::clone(&control.capmail_cfg),
            cfg.capmail_key_path(),
            db.clone(),
            cfg.capmail_active(),
        )
        .await
        .expect("build inactive capmail runtime");
        let mcp = Arc::new(McpServer::with_config_and_db(
            control.clone(),
            cfg.mcp.clone(),
            db,
        ));
        let router = build_router(
            HttpState::new(
                Arc::clone(&control),
                Arc::clone(&mcp),
                Arc::clone(&capmail),
                Some(cfg_path.clone()),
            ),
            &cfg,
        );
        assert!(
            !data_dir.join(".capmail.key").exists(),
            "local soak deploy must never create .capmail.key"
        );
        assert!(!cfg.capmail_active());

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        let cap_404 = client
            .get(format!("{base_url}/api/v1/capmail/status"))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap();
        assert_eq!(cap_404.status(), reqwest::StatusCode::NOT_FOUND);

        let hz: Value = client
            .get(format!("{base_url}/healthz"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(hz["status"], "ok");
        assert_eq!(hz["public_discovery_compiled"], true);
        assert_eq!(hz["engine_ok"], true);

        let doc = get_authed_json(&format!("{base_url}/api/v1/doctor"), Some(&token))
            .await
            .unwrap();
        let zero_disc = doc["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == "compile_time_zero_discovery")
            .expect("doctor must include compile_time_zero_discovery");
        assert_eq!(zero_disc["status"], "warn");
        assert!(zero_disc["detail"]
            .as_str()
            .unwrap()
            .contains("public_bench_soak_mode=true"));

        let priv_bytes =
            sample_torrent_bytes("priv-quarantined", "https://good.tracker/announce", true);
        let priv_err = control
            .add_transfer(AddTransferRequest {
                source: TransferSource::TorrentBytes(priv_bytes),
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
        assert!(
            priv_err.to_string().contains("hard-blocked")
                || matches!(priv_err, MonarrError::Policy(_))
        );

        let pub_bytes =
            sample_torrent_bytes("pub-legal-iso", "https://public.example/announce", false);
        let added = control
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
            .expect("public torrent adds cleanly under bt-public-bench");
        assert!(!added.info_hash.is_empty());

        server_task.abort();
    }
}
