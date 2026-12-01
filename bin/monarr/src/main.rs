mod runtime;

use anyhow::Result;
use clap::{Parser, Subcommand};
use monarr_core::MonarrConfig;
use monarr_kernel::ControlPlane;
use monarr_scoring::{evaluate_release, QualityProfile};
use runtime::MonarrRuntime;
use std::path::PathBuf;
use std::time::Duration;
use tracing::info;
use tracing_subscriber::EnvFilter;

const EXAMPLE_CONFIG: &str = include_str!("../../../monarr.example.toml");

#[derive(Parser)]
#[command(
    name = "monarr",
    version,
    about = "Unified modular Rust *arr, BitTorrent, private-tracker ops, media server, and MCP daemon"
)]
struct Cli {
    /// Path to monarr.toml configuration file
    #[arg(short, long, default_value = "monarr.toml", env = "MONARR_CONFIG")]
    config: PathBuf,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Run the unified Monarr daemon (enabled modules + Web UI/API + HTTP MCP + MediaServer)
    Serve {
        /// Optional override for web server bind address (e.g. 0.0.0.0:8787)
        #[arg(long)]
        bind: Option<String>,
    },
    /// Run native Model Context Protocol (MCP) server over stdio for agentic control
    Mcp,
    /// Generate a documented safe-by-default monarr.toml configuration file
    InitConfig {
        #[arg(short, long, default_value = "monarr.toml")]
        output: PathBuf,
        #[arg(long)]
        force: bool,
    },
    /// Validate configuration, SQLite WAL database, and compiled module wiring
    Check,
    /// Print compiled and enabled module status as JSON
    Status,
    /// Parse and score a release title against a quality profile
    ExplainRelease {
        title: String,
        #[arg(long, default_value = "default")]
        profile: String,
    },
    /// Build a .torrent file (requires 'maker' Cargo feature)
    MakeTorrent {
        input: PathBuf,
        #[arg(short, long)]
        output: Option<PathBuf>,
        #[arg(short, long)]
        announce: Vec<String>,
        #[arg(long)]
        source: Option<String>,
        #[arg(long)]
        public: bool,
    },
}

fn init_logging(level: &str, json: bool, stderr_only: bool) {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(level));
    if json {
        if stderr_only {
            tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_writer(std::io::stderr)
                .json()
                .init();
        } else {
            tracing_subscriber::fmt()
                .with_env_filter(filter)
                .json()
                .init();
        }
    } else if stderr_only {
        tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_writer(std::io::stderr)
            .init();
    } else {
        tracing_subscriber::fmt().with_env_filter(filter).init();
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    match cli.command {
        Commands::InitConfig { output, force } => {
            if output.exists() && !force {
                anyhow::bail!(
                    "'{}' already exists (pass --force to overwrite)",
                    output.display()
                );
            }
            std::fs::write(&output, EXAMPLE_CONFIG)?;
            println!("Wrote example config to {}", output.display());
            return Ok(());
        }
        Commands::ExplainRelease { title, profile } => {
            let prof = QualityProfile::preset(&profile);
            let exp = evaluate_release(&title, &prof);
            println!("{}", serde_json::to_string_pretty(&exp)?);
            return Ok(());
        }
        Commands::MakeTorrent {
            input,
            output,
            announce,
            source,
            public,
        } => {
            #[cfg(feature = "maker")]
            {
                let built = monarr_maker::build_torrent(&monarr_maker::MakeTorrentOptions {
                    input_path: input.clone(),
                    announce_urls: announce,
                    private: !public,
                    piece_length: None,
                    source_tag: source,
                    comment: None,
                    created_by: format!("Monarr/{}", env!("CARGO_PKG_VERSION")),
                })?;
                let out_path = output.unwrap_or_else(|| {
                    let name = input
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_else(|| "output".into());
                    PathBuf::from(format!("{name}.torrent"))
                });
                std::fs::write(&out_path, &built.bytes)?;
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "output": out_path,
                        "info_hash_v1": built.metainfo.info_hash_v1_hex,
                        "piece_length": built.metainfo.piece_length,
                        "pieces": built.metainfo.pieces_v1.len(),
                        "private": built.metainfo.is_private,
                        "total_size": built.metainfo.total_size,
                    }))?
                );
                return Ok(());
            }
            #[cfg(not(feature = "maker"))]
            {
                let _ = (input, output, announce, source, public);
                anyhow::bail!("'maker' Cargo feature is not compiled in this binary");
            }
        }
        Commands::Check => {
            let cfg = MonarrConfig::load_or_default(&cli.config)?;
            let rt = MonarrRuntime::build(cfg).await?;
            let status = rt.status_json().await?;
            println!("{}", serde_json::to_string_pretty(&status)?);
            return Ok(());
        }
        Commands::Status => {
            let cfg = MonarrConfig::load_or_default(&cli.config)?;
            let rt = MonarrRuntime::build(cfg).await?;
            let status = rt.status_json().await?;
            let modules = rt.list_modules().await;
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "status": status,
                    "modules": modules,
                }))?
            );
            return Ok(());
        }
        Commands::Mcp => {
            let cfg = MonarrConfig::load_or_default(&cli.config)?;
            init_logging(&cfg.general.log_level, cfg.general.log_json, true);
            #[cfg(feature = "mcp")]
            {
                let rt = MonarrRuntime::build(cfg).await?;
                let server = monarr_mcp::McpServer::new(rt);
                server.serve_stdio().await?;
                return Ok(());
            }
            #[cfg(not(feature = "mcp"))]
            {
                anyhow::bail!("'mcp' Cargo feature is not compiled in this binary");
            }
        }
        Commands::Serve { bind } => {
            let mut cfg = MonarrConfig::load_or_default(&cli.config)?;
            if let Some(b) = bind {
                cfg.web.bind_addr = b;
            }
            let shutdown_timeout = Duration::from_secs(cfg.general.shutdown_timeout_secs.max(3));
            init_logging(&cfg.general.log_level, cfg.general.log_json, false);

            let rt = MonarrRuntime::build(cfg).await?;
            rt.registry.start_enabled().await;
            info!(
                version = env!("CARGO_PKG_VERSION"),
                "monarr daemon started; press Ctrl-C to stop gracefully"
            );

            shutdown_signal().await;
            info!("shutdown signal received; flushing active modules and announces");
            rt.registry.shutdown_all(shutdown_timeout).await;
            info!("monarr exited cleanly");
            return Ok(());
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
