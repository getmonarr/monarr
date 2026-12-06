mod auto_triage;
mod email;
mod email_template;
mod globe;
mod runtime;
mod transition;

#[cfg(target_env = "musl")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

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
    /// List active transfers as JSON (CLI parity with MCP monarr_transfers_list)
    Transfers {
        #[arg(long)]
        q: Option<String>,
        #[arg(long)]
        limit: Option<usize>,
    },
    /// Run read-only Guardian audit as JSON (CLI parity with MCP monarr_guardian_audit)
    GuardianAudit,
    /// List compiled and enabled modules as JSON (CLI parity with MCP monarr_modules_list)
    Modules,
    /// Non-destructively import catalog items or indexers from Sonarr, Radarr, or Prowlarr
    ImportArr {
        /// Source app kind: sonarr | radarr | prowlarr
        #[arg(long)]
        kind: String,
        /// Base URL of the upstream *arr instance (e.g. http://127.0.0.1:8989)
        #[arg(long)]
        url: String,
        /// Upstream API key (or ARR_API_KEY env var)
        #[arg(long, env = "ARR_API_KEY")]
        api_key: String,
        /// Persist imported catalog items into Monarr's DB (omit for safe dry-run)
        #[arg(long)]
        apply: bool,
    },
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
    /// Horizon multi-source TV & Movie schedule radar and bounded LLM curator
    Horizon {
        #[command(subcommand)]
        action: HorizonCommands,
    },
    /// First-class Plex Media Server integration (status, sections, drift audit, path-scoped scan)
    Plex {
        #[command(subcommand)]
        action: PlexCommands,
    },
    /// Native Monarr metadata & unified artwork tools (status, lookup, backfill refresh)
    Metadata {
        #[command(subcommand)]
        action: MetadataCommands,
    },
    /// Inspect or update per-tracker BitTorrent backend routes (e.g. qbittorrent vs native_bt)
    BtRoute {
        /// Tracker domain pattern to route (e.g. passthepopcorn.me)
        #[arg(long)]
        tracker: Option<String>,
        /// Target backend (qbittorrent | native_bt | transmission | usenet)
        #[arg(long)]
        backend: Option<String>,
        /// Remove an existing tracker route
        #[arg(long)]
        remove: Option<String>,
        /// Set the default transfer backend
        #[arg(long)]
        default: Option<String>,
    },
    /// Losslessly migrate transfers between backends (dry-run by default; pass --execute to apply)
    BtMigrate {
        /// Source backend (qbittorrent | native_bt | transmission)
        #[arg(long, default_value = "qbittorrent")]
        from: String,
        /// Target backend (qbittorrent | native_bt | transmission)
        #[arg(long, default_value = "native_bt")]
        to: String,
        /// Filter by tracker domain substring (e.g. passthepopcorn.me)
        #[arg(long)]
        tracker: Option<String>,
        /// Restrict to specific info_hash(es), repeatable
        #[arg(long = "hash")]
        hashes: Vec<String>,
        /// Apply migration (omit for safe dry-run)
        #[arg(long)]
        execute: bool,
        /// Remove migrated transfers from source client (torrent-only; never deletes files)
        #[arg(long)]
        remove_source: bool,
        /// Skip piece re-hash check on target when files are verified on disk
        #[arg(long)]
        skip_hash_check: bool,
        /// Flip tracker_routes to target backend if all migrated transfers succeed
        #[arg(long)]
        flip_route: bool,
    },
    /// Manage encrypted write-only credentials in the SQLite vault (never prints plaintext)
    Secrets {
        #[command(subcommand)]
        action: SecretsCommands,
    },
    /// Scan specific infohashes or local non-BTN transfers against BTN getTorrents({"hash": ...})
    CrossSeedBtnHashes {
        /// Specific 40-char SHA-1 infohash(es) to query (omit to scan active non-BTN transfers)
        #[arg(long = "hash")]
        hashes: Vec<String>,
        /// Filter active transfers by tracker domain substring (e.g. passthepopcorn.me)
        #[arg(long)]
        tracker: Option<String>,
        /// Maximum active transfers to scan when --hash is omitted (1..=250)
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
    /// Inspect, checkpoint, or compactly back up the SQLite database using bundled SQLite
    Db {
        #[command(subcommand)]
        action: DbCommands,
    },
    /// Zero-config *arr stack transition service (discover, shadow sync, parity, cutover, rollback)
    Transition {
        #[command(subcommand)]
        action: TransitionCommands,
    },
    /// YouTube / ytdl-sub presets, YAML import, and RSS feed polling
    Feeds {
        #[command(subcommand)]
        action: FeedsCommands,
    },
    /// Kometa smart collections, YAML import, Plex sync, and poster overlays
    Collections {
        #[command(subcommand)]
        action: CollectionsCommands,
    },
    /// Recyclarr policy & custom format YAML synchronization
    Policy {
        #[command(subcommand)]
        action: PolicyCommands,
    },
    /// Cross-seed proactive torrent search and verification
    CrossSeed {
        #[command(subcommand)]
        action: CrossSeedCommands,
    },
    /// Guardian safety, orphan staging, and Cleanuperr audit
    Guardian {
        #[command(subcommand)]
        action: GuardianCommands,
    },
    /// Internal isolated overlay renderer worker (reads JSON from stdin, writes JSON to stdout)
    #[command(hide = true)]
    WorkerRenderOverlay,
}

#[derive(Subcommand)]
enum TransitionCommands {
    /// Show current transition session status, phase, and rollback snapshots
    Status,
    /// Auto-discover local Docker / Compose / Unraid / native *arr stacks (read-only)
    Discover {
        #[arg(long = "root")]
        roots: Vec<PathBuf>,
        #[arg(long = "compose")]
        compose: Vec<PathBuf>,
        #[arg(long)]
        docker_socket: Option<PathBuf>,
        #[arg(long)]
        no_localhost: bool,
        #[arg(long = "remote")]
        remote: Vec<String>,
    },
    /// Sync discovered stack into Monarr shadow mode (dry_run/read_only/listen_only)
    Shadow {
        /// Optional local output path for the generated secret-free monarr.toml when --apply is set (CLI-only; HTTP/MCP confine exports to {data_dir}/transition/exports)
        #[arg(long)]
        write_config: Option<PathBuf>,
        /// Persist and execute Shadow Sync (omit for dry-run preview)
        #[arg(long)]
        apply: bool,
    },
    /// Evaluate Parity Scorecard against discovered upstream stack
    Parity,
    /// Progressively cut over selected domains to active Monarr control (dry-run by default)
    Cutover {
        /// Comma-separated or repeated domains (tv,movies,subtitles,indexers,racer,crossseed,requests,retention,transfers,compat_shims,plex)
        #[arg(long = "domain")]
        domains: Vec<String>,
        #[arg(long, default_value_t = true)]
        compat_shims: bool,
        #[arg(long)]
        migrate_transfers: bool,
        /// Apply cutover (omit for safe dry-run)
        #[arg(long)]
        apply: bool,
    },
    /// Roll back Monarr to a pre-cutover snapshot (dry-run by default)
    Rollback {
        #[arg(long)]
        snapshot: Option<String>,
        /// Apply rollback (omit for safe dry-run)
        #[arg(long)]
        apply: bool,
    },
    /// Print or export secret-free monarr.toml, docker-compose.monarr.yml, proxy snippets, and runbooks
    Artifacts {
        #[arg(long)]
        out_dir: Option<PathBuf>,
    },
    /// One-command guided transition: Discover -> Shadow Sync -> Parity Scorecard
    Run {
        #[arg(long = "root")]
        roots: Vec<PathBuf>,
        #[arg(long = "compose")]
        compose: Vec<PathBuf>,
        /// Optional local output path for the generated secret-free monarr.toml when --apply is set (CLI-only; HTTP/MCP confine exports to {data_dir}/transition/exports)
        #[arg(long)]
        write_config: Option<PathBuf>,
        #[arg(long)]
        apply: bool,
    },
}

#[derive(Subcommand)]
enum FeedsCommands {
    /// Import a ytdl-sub configuration YAML (dry-run by default; pass --apply to persist)
    ImportYtdlSub {
        /// Path to ytdl-sub config.yaml
        file: PathBuf,
        /// Optional path to subscriptions/tvdl YAML
        #[arg(long)]
        tvdl: Option<PathBuf>,
        /// Optional path to existing downloaded media root to seed/match
        #[arg(long)]
        scan_existing: Option<PathBuf>,
        /// Optional path to ytdl-sub archive directory
        #[arg(long)]
        archive_dir: Option<PathBuf>,
        /// Persist imported presets/subscriptions (omit for dry-run preview)
        #[arg(long)]
        apply: bool,
    },
    /// List YouTube / ytdl-sub presets as JSON
    Presets,
    /// List RSS feeds, inspect items (--feed-id), poll a feed (--poll), or add a feed (`rss add <url>`)
    Rss {
        #[arg(long)]
        feed_id: Option<String>,
        #[arg(long)]
        poll: Option<String>,
        #[command(subcommand)]
        action: Option<RssFeedCommands>,
    },
}

#[derive(Subcommand)]
enum RssFeedCommands {
    /// Add a new RSS / Atom / Podcast feed subscription
    Add {
        /// Feed URL
        url: String,
        #[arg(long)]
        title: Option<String>,
        #[arg(long)]
        preset_id: Option<String>,
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Subcommand)]
enum CollectionsCommands {
    /// Import a Kometa YAML collections/overlays file (dry-run by default; pass --apply to persist)
    ImportYaml {
        file: PathBuf,
        #[arg(long)]
        apply: bool,
    },
    /// Sync Kometa collection rules to Plex (dry-run by default; pass --apply to write)
    Sync {
        #[arg(long)]
        apply: bool,
        #[arg(long = "rule")]
        rule_ids: Vec<String>,
    },
    /// Render and upload Kometa poster overlays (dry-run by default; pass --apply to apply)
    OverlaysApply {
        #[arg(long)]
        item_id: Option<String>,
        #[arg(long)]
        apply: bool,
    },
    /// Restore original posters and reset Kometa overlay state
    OverlaysReset {
        #[arg(long)]
        item_id: Option<String>,
    },
}

#[derive(Subcommand)]
enum PolicyCommands {
    /// Import a Recyclarr YAML policy configuration (dry-run by default; pass --apply to persist)
    ImportYaml {
        file: PathBuf,
        #[arg(long)]
        apply: bool,
    },
}

#[derive(Subcommand)]
enum CrossSeedCommands {
    /// Run a proactive cross-seed search scan (dry-run by default; pass --apply to grab)
    Search {
        #[arg(long)]
        apply: bool,
        #[arg(long)]
        limit: Option<usize>,
        #[arg(long)]
        tracker: Option<String>,
    },
}

#[derive(Subcommand)]
enum GuardianCommands {
    /// Run read-only Guardian audit as JSON
    Audit,
}

#[derive(Subcommand)]
enum DbCommands {
    /// Run PRAGMA quick_check (or full PRAGMA integrity_check with --full)
    Check {
        /// Run full B-tree / index PRAGMA integrity_check instead of quick_check
        #[arg(long)]
        full: bool,
    },
    /// Flush WAL frames cleanly into the main database file (PRAGMA wal_checkpoint(TRUNCATE))
    Checkpoint,
    /// Create a compacted, zero-WAL consistent snapshot using VACUUM INTO
    Backup {
        /// Destination file path for the snapshot DB
        output: PathBuf,
    },
}

#[derive(Subcommand)]
enum SecretsCommands {
    /// List known & stored secret slots with masked hints (never prints plaintext)
    List,
    /// Encrypt and store a secret using hidden TTY input or --from-stdin
    Set {
        /// Secret slot key (e.g. btn.api_key, qbit.password, prowlarr.api_key)
        key: String,
        /// Optional human-readable label override
        #[arg(long)]
        label: Option<String>,
        /// Read secret value from stdin (safe for pipes and minimal containers)
        #[arg(long)]
        from_stdin: bool,
        /// Run live verification immediately after storing (for supported keys like btn.api_key)
        #[arg(long)]
        verify: bool,
    },
    /// Delete a stored secret from the vault
    Delete { key: String },
    /// Extract BTN API key from configured Prowlarr and seal into vault as btn.api_key
    ImportBtnFromProwlarr {
        /// Probe Prowlarr and report masked hint without writing to the vault
        #[arg(long)]
        dry_run: bool,
        /// Verify the imported BTN key live against BTN JSON-RPC v1 userInfo
        #[arg(long)]
        verify: bool,
    },
    /// Extract tracker passkey(s) from a .torrent file, hidden-input announce URL, or active transfers and seal into the vault without ever printing plaintext
    ExtractPasskey {
        /// Path to a local .torrent file
        #[arg(long)]
        torrent: Option<std::path::PathBuf>,
        /// Read announce URL via hidden TTY prompt or piped stdin (never pass secrets as CLI flags)
        #[arg(long)]
        announce_url_stdin: bool,
        /// Extract directly from active download client transfers via TransferRouter
        #[arg(long)]
        from_transfers: bool,
        /// Optional tracker domain substring filter when scanning active transfers
        #[arg(long)]
        tracker: Option<String>,
        /// Optional specific transfer infohash when extracting from active transfers
        #[arg(long)]
        info_hash: Option<String>,
        /// Optional vault secret key override (e.g. btn.passkey)
        #[arg(long)]
        key: Option<String>,
        /// Optional human-readable label override
        #[arg(long)]
        label: Option<String>,
        /// Overwrite existing stored passkey if a different passkey is extracted
        #[arg(long)]
        overwrite: bool,
    },
}

#[derive(Subcommand)]
enum PlexCommands {
    /// Print Plex connection health, active sessions, sections, and recent scans as JSON
    Status,
    /// Print discovered Plex library sections and mapped locations
    Sections,
    /// Run 3-way drift audit across Disk, Monarr Catalog, and Plex Library
    Drift,
    /// Trigger a targeted path-scoped Plex scan (dry-run by default; pass --apply to execute)
    Scan {
        #[arg(long)]
        path: Option<String>,
        #[arg(long)]
        section: Option<String>,
        #[arg(long)]
        apply: bool,
    },
}

#[derive(Subcommand)]
enum MetadataCommands {
    /// Print native metadata coverage stats, TMDB key state, and cache configuration as JSON
    Status,
    /// Search native TMDB/TVMaze providers for movies or TV series
    Lookup {
        #[arg(long, default_value = "tv")]
        kind: String,
        query: String,
        #[arg(long)]
        year: Option<i32>,
    },
    /// Hydrate missing metadata and artwork (defaults to missing-only batch)
    Refresh {
        #[arg(long)]
        item_id: Option<String>,
        #[arg(long)]
        kind: Option<String>,
        #[arg(long)]
        all: bool,
        #[arg(long)]
        force: bool,
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
}

#[derive(Subcommand)]
enum HorizonCommands {
    /// Print Horizon title/event/conflict stats and source health as JSON
    Status,
    /// List newly added TV & Movie titles (PoGDesign Recent Additions equivalent + Movies)
    Recent {
        #[arg(long)]
        kind: Option<String>,
        #[arg(long)]
        genre: Option<String>,
        #[arg(long)]
        network: Option<String>,
        #[arg(long, default_value = "recent")]
        sort: String,
        #[arg(long, default_value_t = 24)]
        limit: usize,
    },
    /// List monthly New & Returning TV Shows and Movies releasing in YYYY-MM
    Premieres {
        #[arg(long)]
        month: Option<String>,
        #[arg(long)]
        kind: Option<String>,
        #[arg(long)]
        milestone: Option<String>,
        #[arg(long, default_value = "date")]
        sort: String,
        #[arg(long)]
        q: Option<String>,
    },
    /// Scrape enabled TV & Movie schedule sources and reconcile into SQLite
    Sync {
        /// Restrict sync to specific source(s), repeatable (e.g. --source tvmaze --source pogdesign)
        #[arg(long = "source")]
        sources: Vec<String>,
    },
    /// Query upcoming TV episodes and Movie release milestones with countdowns
    Next {
        #[arg(long)]
        kind: Option<String>,
        #[arg(long)]
        milestone: Option<String>,
        #[arg(long)]
        in_library: bool,
        #[arg(long)]
        days: Option<u16>,
        #[arg(long)]
        q: Option<String>,
        #[arg(long, default_value_t = 25)]
        limit: usize,
    },
    /// List Horizon reconciliation conflicts (date discrepancies, entity ambiguities, parser drift)
    Conflicts {
        #[arg(long, default_value = "open")]
        status: String,
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
    /// Run bounded LLM curator over open Horizon conflicts (dry-run by default; pass --apply to write)
    Curate {
        /// Apply validated high-confidence decisions to SQLite (omit for safe dry-run)
        #[arg(long)]
        apply: bool,
        /// One-shot backend override (agy | claude | codex | ollama | cli | http)
        #[arg(long)]
        backend: Option<String>,
        #[arg(long)]
        limit: Option<usize>,
    },
    /// Manually resolve an open Horizon conflict
    Resolve {
        conflict_id: String,
        #[arg(long)]
        decision: String,
        #[arg(long)]
        observation_id: Option<String>,
        #[arg(long)]
        source_title_id: Option<String>,
        #[arg(long)]
        target_title_id: Option<String>,
        #[arg(long)]
        reason: Option<String>,
    },
}

fn init_logging(level: &str, json: bool, stderr_only: bool) {
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;

    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(level));
    let capture = crate::auto_triage::TracingErrorCaptureLayer;
    let reg = tracing_subscriber::registry().with(filter).with(capture);
    if json {
        if stderr_only {
            reg.with(
                tracing_subscriber::fmt::layer()
                    .with_writer(std::io::stderr)
                    .json(),
            )
            .init();
        } else {
            reg.with(tracing_subscriber::fmt::layer().json()).init();
        }
    } else if stderr_only {
        reg.with(tracing_subscriber::fmt::layer().with_writer(std::io::stderr))
            .init();
    } else {
        reg.with(tracing_subscriber::fmt::layer()).init();
    }
}

fn configured_worker_threads(constrained_256m: bool) -> usize {
    if let Ok(raw) = std::env::var("TOKIO_WORKER_THREADS") {
        if let Ok(parsed) = raw.trim().parse::<usize>() {
            return parsed.clamp(1, 32);
        }
    }
    let default_cap = if constrained_256m { 2 } else { 4 };
    std::thread::available_parallelism()
        .map(|n| n.get().min(default_cap))
        .unwrap_or(default_cap)
        .clamp(1, 32)
}

fn main() -> Result<()> {
    let budget = monarr_kernel::ContainerMemoryBudget::detect();
    let workers = configured_worker_threads(budget.constrained_256m);
    let max_blocking = if budget.constrained_256m { 6 } else { 8 };
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(workers)
        .max_blocking_threads(max_blocking)
        .enable_all()
        .build()?;
    rt.block_on(async_main())
}

async fn async_main() -> Result<()> {
    let cli = Cli::parse();

    match cli.command {
        Commands::WorkerRenderOverlay => {
            #[cfg(feature = "collections")]
            {
                monarr_arr::postops::kometa::overlays::run_overlay_worker_stdio()?;
                Ok(())
            }
            #[cfg(not(feature = "collections"))]
            {
                anyhow::bail!("worker-render-overlay requires 'collections' feature");
            }
        }
        Commands::InitConfig { output, force } => {
            if output.exists() && !force {
                anyhow::bail!(
                    "'{}' already exists (pass --force to overwrite)",
                    output.display()
                );
            }
            std::fs::write(&output, EXAMPLE_CONFIG)?;
            println!("Wrote example config to {}", output.display());
            Ok(())
        }
        Commands::ExplainRelease { title, profile } => {
            let prof = QualityProfile::preset(&profile);
            let exp = evaluate_release(&title, &prof);
            println!("{}", serde_json::to_string_pretty(&exp)?);
            Ok(())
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
                let is_btn = source
                    .as_deref()
                    .map(|s| s.eq_ignore_ascii_case("BTN"))
                    .unwrap_or(false)
                    || announce.iter().any(|u| {
                        u.to_ascii_lowercase().contains("landof.tv")
                            || u.to_ascii_lowercase().contains("broadcasthe.net")
                    });
                let opts = if is_btn && !public {
                    monarr_maker::MakeTorrentOptions::btn_preset(
                        input.clone(),
                        announce,
                        format!("Monarr/{}", env!("CARGO_PKG_VERSION")),
                    )
                } else {
                    monarr_maker::MakeTorrentOptions {
                        input_path: input.clone(),
                        announce_urls: announce,
                        private: !public,
                        piece_length: None,
                        source_tag: source,
                        entropy: None,
                        randomize_entropy: false,
                        comment: None,
                        created_by: format!("Monarr/{}", env!("CARGO_PKG_VERSION")),
                    }
                };
                let built = monarr_maker::build_torrent(&opts)?;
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
                Ok(())
            }
            #[cfg(not(feature = "maker"))]
            {
                let _ = (input, output, announce, source, public);
                anyhow::bail!("'maker' Cargo feature is not compiled in this binary");
            }
        }
        Commands::Check => {
            let cfg = MonarrConfig::load_or_default(&cli.config)?;
            let dl_roots = cfg.storage.download_roots.clone();
            let media_roots = cfg.storage.media_roots.clone();
            let rt = MonarrRuntime::build(cfg).await?;
            let quick_check = rt.db.quick_check().await?;
            let db_healthy = quick_check.len() == 1 && quick_check[0].eq_ignore_ascii_case("ok");
            let mut status = rt.status_json().await?;
            let mut preflight = Vec::new();
            if !dl_roots.is_empty() && !media_roots.is_empty() {
                for dl in &dl_roots {
                    for media in &media_roots {
                        let (same, warning) =
                            match monarr_storage::StorageEngine::same_filesystem(dl, media) {
                                Ok(true) => (true, None),
                                Ok(false) => (
                                    false,
                                    Some("download_root and media_root are on different filesystems; hardlinks will fall back to copies".to_string()),
                                ),
                                Err(e) => (false, Some(format!("stat failed: {e}"))),
                            };
                        preflight.push(serde_json::json!({
                            "download_root": dl,
                            "media_root": media,
                            "same_filesystem": same,
                            "warning": warning,
                        }));
                    }
                }
            }
            if let Some(obj) = status.as_object_mut() {
                obj.insert(
                    "hardlink_preflight".into(),
                    serde_json::Value::Array(preflight),
                );
                obj.insert("db_healthy".into(), serde_json::Value::Bool(db_healthy));
                obj.insert("quick_check".into(), serde_json::json!(quick_check));
            }
            println!("{}", serde_json::to_string_pretty(&status)?);
            Ok(())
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
            Ok(())
        }
        Commands::Transfers { q, limit } => {
            let cfg = MonarrConfig::load_or_default(&cli.config)?;
            let rt = MonarrRuntime::build(cfg).await?;
            let mut transfers = rt.list_transfers().await?;
            if let Some(ref needle) = q {
                let n = needle.to_ascii_lowercase();
                transfers.retain(|t| {
                    t.name.to_ascii_lowercase().contains(&n)
                        || t.info_hash.to_ascii_lowercase().contains(&n)
                });
            }
            let total = transfers.len();
            if let Some(lim) = limit {
                transfers.truncate(lim);
            }
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "total": total,
                    "count": transfers.len(),
                    "transfers": transfers,
                }))?
            );
            Ok(())
        }
        Commands::GuardianAudit => {
            let cfg = MonarrConfig::load_or_default(&cli.config)?;
            let rt = MonarrRuntime::build(cfg).await?;
            let audit = rt.guardian_audit().await?;
            println!("{}", serde_json::to_string_pretty(&audit)?);
            Ok(())
        }
        Commands::Modules => {
            let cfg = MonarrConfig::load_or_default(&cli.config)?;
            let rt = MonarrRuntime::build(cfg).await?;
            let modules = rt.list_modules().await;
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({ "modules": modules }))?
            );
            Ok(())
        }
        Commands::ImportArr {
            kind,
            url,
            api_key,
            apply,
        } => {
            #[cfg(any(feature = "media-tv", feature = "media-movies"))]
            {
                let src =
                    monarr_media::import_arr::ArrSourceKind::parse(&kind).ok_or_else(|| {
                        anyhow::anyhow!(
                            "unknown --kind '{kind}' (expected sonarr, radarr, or prowlarr)"
                        )
                    })?;
                let cfg = MonarrConfig::load_or_default(&cli.config)?;
                let db = monarr_db::Database::open(&cfg.resolved_db_path())?;
                let summary =
                    monarr_media::import_arr::import_from_arr(src, &url, &api_key, &db, !apply)
                        .await?;
                println!("{}", serde_json::to_string_pretty(&summary)?);
                Ok(())
            }
            #[cfg(not(any(feature = "media-tv", feature = "media-movies")))]
            {
                let _ = (kind, url, api_key, apply);
                anyhow::bail!("at least one 'media-*' Cargo feature is required for import-arr");
            }
        }
        Commands::BtRoute {
            tracker,
            backend,
            remove,
            default,
        } => {
            let cfg = MonarrConfig::load_or_default(&cli.config)?;
            let rt = MonarrRuntime::build(cfg).await?;
            let has_mutation = tracker.is_some() || remove.is_some() || default.is_some();
            let res = if has_mutation {
                let mut patch = serde_json::Map::new();
                if let Some(t) = tracker {
                    patch.insert("tracker".to_string(), serde_json::Value::String(t));
                }
                if let Some(b) = backend {
                    patch.insert("backend".to_string(), serde_json::Value::String(b));
                }
                if let Some(r) = remove {
                    patch.insert("remove_tracker".to_string(), serde_json::Value::String(r));
                }
                if let Some(d) = default {
                    patch.insert("default_backend".to_string(), serde_json::Value::String(d));
                }
                rt.update_transfer_route(serde_json::Value::Object(patch))
                    .await?
            } else {
                rt.transfer_routing_status().await?
            };
            println!("{}", serde_json::to_string_pretty(&res)?);
            Ok(())
        }
        Commands::BtMigrate {
            from,
            to,
            tracker,
            hashes,
            execute,
            remove_source,
            skip_hash_check,
            flip_route,
        } => {
            let cfg = MonarrConfig::load_or_default(&cli.config)?;
            let rt = MonarrRuntime::build(cfg).await?;
            let req = serde_json::json!({
                "source_backend": from,
                "target_backend": to,
                "tracker_filter": tracker,
                "info_hashes": hashes,
                "dry_run": !execute,
                "remove_source": remove_source,
                "skip_hash_check": skip_hash_check,
                "flip_tracker_route": flip_route,
            });
            let res = rt.migrate_transfers(req).await?;
            println!("{}", serde_json::to_string_pretty(&res)?);
            Ok(())
        }
        Commands::Mcp => {
            let cfg = MonarrConfig::load_or_default(&cli.config)?;
            init_logging(&cfg.general.log_level, cfg.general.log_json, true);
            #[cfg(feature = "mcp")]
            {
                let mcp_cfg = cfg.mcp.clone();
                let rt = MonarrRuntime::build(cfg).await?;
                rt.registry.require_enabled(monarr_core::ModuleId::Mcp)?;
                let db = rt.db.clone();
                let server = monarr_mcp::McpServer::with_config_and_db(rt, mcp_cfg, db);
                server.serve_stdio().await?;
                Ok(())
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
            let shutdown_timeout =
                Duration::from_secs(cfg.general.shutdown_timeout_secs.clamp(3, 16));
            init_logging(&cfg.general.log_level, cfg.general.log_json, false);
            crate::auto_triage::install_panic_capture_hook();

            let rt = MonarrRuntime::build(cfg).await?;
            rt.registry.start_enabled().await;
            {
                let scan_rt = std::sync::Arc::clone(&rt);
                let scan_cancel = rt.core_cancel.child_token();
                let scan_handle = tokio::spawn(async move {
                    let roots = scan_rt.configured_scan_roots().await;
                    if !roots.is_empty() {
                        tokio::select! {
                            _ = scan_cancel.cancelled() => {
                                tracing::info!("boot filesystem inode scan cancelled by shutdown");
                            }
                            res = scan_rt.storage.scan_roots(&roots, false) => match res {
                                Ok(rep) => tracing::info!(
                                    files_indexed = rep.files_indexed,
                                    unique_inodes = rep.stats.unique_inodes,
                                    shared_hardlink_files = rep.stats.shared_hardlink_files,
                                    skipped_entries = rep.skipped_entries,
                                    duration_ms = rep.duration_ms,
                                    "boot filesystem inode inventory complete"
                                ),
                                Err(e) => {
                                    tracing::warn!(error = %e, "boot filesystem inode scan failed")
                                }
                            }
                        }
                    }
                });
                rt.register_core_task("boot_inode_scan", scan_handle).await;
            }
            info!(
                version = env!("CARGO_PKG_VERSION"),
                "monarr daemon started; press Ctrl-C to stop gracefully"
            );

            shutdown_signal().await;
            info!(
                budget_secs = shutdown_timeout.as_secs(),
                "shutdown signal received; stopping modules, draining core tasks, and truncating WAL"
            );
            let summary = rt.shutdown(shutdown_timeout).await;
            info!(
                elapsed_ms = summary.elapsed.as_millis() as u64,
                core_tasks_drained = summary.core_tasks_drained,
                core_tasks_aborted = summary.core_tasks_aborted,
                telemetry_flushed = summary.telemetry_flushed,
                wal_busy = summary.wal_checkpoint.map(|(b, _, _)| b),
                wal_log = summary.wal_checkpoint.map(|(_, l, _)| l),
                wal_checkpointed = summary.wal_checkpoint.map(|(_, _, c)| c),
                "monarr exited cleanly"
            );
            Ok(())
        }
        Commands::Horizon { action } => {
            let cfg = MonarrConfig::load_or_default(&cli.config)?;
            let rt = MonarrRuntime::build(cfg).await?;
            let out = match action {
                HorizonCommands::Status => rt.horizon_status().await?,
                HorizonCommands::Recent {
                    kind,
                    genre,
                    network,
                    sort,
                    limit,
                } => {
                    rt.horizon_recent(serde_json::json!({
                        "kind": kind,
                        "genre": genre,
                        "network": network,
                        "sort": sort,
                        "limit": limit,
                    }))
                    .await?
                }
                HorizonCommands::Premieres {
                    month,
                    kind,
                    milestone,
                    sort,
                    q,
                } => {
                    rt.horizon_premieres(serde_json::json!({
                        "month": month,
                        "kind": kind,
                        "milestone": milestone,
                        "sort": sort,
                        "q": q,
                    }))
                    .await?
                }
                HorizonCommands::Sync { sources } => {
                    let filter = if sources.is_empty() {
                        None
                    } else {
                        Some(sources)
                    };
                    rt.horizon_sync(filter).await?
                }
                HorizonCommands::Next {
                    kind,
                    milestone,
                    in_library,
                    days,
                    q,
                    limit,
                } => {
                    rt.horizon_next(serde_json::json!({
                        "kind": kind,
                        "milestone": milestone,
                        "in_library": in_library,
                        "days": days,
                        "q": q,
                        "limit": limit,
                    }))
                    .await?
                }
                HorizonCommands::Conflicts { status, limit } => {
                    rt.horizon_conflicts(Some(&status), limit).await?
                }
                HorizonCommands::Curate {
                    apply,
                    backend,
                    limit,
                } => rt.horizon_curate(!apply, limit, backend).await?,
                HorizonCommands::Resolve {
                    conflict_id,
                    decision,
                    observation_id,
                    source_title_id,
                    target_title_id,
                    reason,
                } => {
                    rt.horizon_resolve_conflict(
                        &conflict_id,
                        serde_json::json!({
                            "decision": decision,
                            "chosen_observation_id": observation_id,
                            "source_title_id": source_title_id,
                            "target_title_id": target_title_id,
                            "reasoning": reason,
                        }),
                    )
                    .await?
                }
            };
            println!("{}", serde_json::to_string_pretty(&out)?);
            Ok(())
        }
        Commands::Plex { action } => {
            let cfg = MonarrConfig::load_or_default(&cli.config)?;
            let rt = MonarrRuntime::build(cfg).await?;
            let out = match action {
                PlexCommands::Status => rt.plex_status().await?,
                PlexCommands::Sections => {
                    let st = rt.plex_status().await?;
                    st.get("sections")
                        .cloned()
                        .unwrap_or_else(|| serde_json::json!([]))
                }
                PlexCommands::Drift => rt.plex_drift().await?,
                PlexCommands::Scan {
                    path,
                    section,
                    apply,
                } => {
                    rt.plex_scan(serde_json::json!({
                        "path": path,
                        "section_key": section,
                        "dry_run": !apply,
                    }))
                    .await?
                }
            };
            println!("{}", serde_json::to_string_pretty(&out)?);
            Ok(())
        }
        Commands::Metadata { action } => {
            let cfg = MonarrConfig::load_or_default(&cli.config)?;
            let rt = MonarrRuntime::build(cfg).await?;
            let out = match action {
                MetadataCommands::Status => rt.metadata_status().await?,
                MetadataCommands::Lookup { kind, query, year } => {
                    rt.metadata_lookup(&kind, &query, year).await?
                }
                MetadataCommands::Refresh {
                    item_id,
                    kind,
                    all,
                    force,
                    limit,
                } => {
                    rt.metadata_refresh(serde_json::json!({
                        "item_id": item_id,
                        "kind": kind,
                        "missing_only": !all,
                        "force": force,
                        "limit": limit,
                    }))
                    .await?
                }
            };
            println!("{}", serde_json::to_string_pretty(&out)?);
            Ok(())
        }
        Commands::Secrets { action } => {
            let cfg = MonarrConfig::load_or_default(&cli.config)?;
            let rt = MonarrRuntime::build(cfg).await?;
            match action {
                SecretsCommands::List => {
                    let res = rt.secrets_list().await?;
                    println!("{}", serde_json::to_string_pretty(&res)?);
                }
                SecretsCommands::Set {
                    key,
                    label,
                    from_stdin,
                    verify,
                } => {
                    let key = monarr_core::validate_secret_key(&key)?;
                    let secret_val = read_secret_input(&key, from_stdin)?;
                    let res = rt
                        .secrets_set(
                            &key,
                            serde_json::json!({
                                "value": secret_val,
                                "label": label,
                                "verify": verify,
                            }),
                        )
                        .await?;
                    println!("{}", serde_json::to_string_pretty(&res)?);
                }
                SecretsCommands::Delete { key } => {
                    let res = rt.secrets_delete(&key).await?;
                    println!("{}", serde_json::to_string_pretty(&res)?);
                }
                SecretsCommands::ImportBtnFromProwlarr { dry_run, verify } => {
                    let out = import_btn_from_prowlarr(&rt, dry_run, verify).await?;
                    println!("{}", serde_json::to_string_pretty(&out)?);
                }
                SecretsCommands::ExtractPasskey {
                    torrent,
                    announce_url_stdin,
                    from_transfers,
                    tracker,
                    info_hash,
                    key,
                    label,
                    overwrite,
                } => {
                    use std::io::IsTerminal as _;
                    let payload = if let Some(path) = torrent {
                        let meta = std::fs::metadata(&path)?;
                        if meta.len() > monarr_core::MAX_TORRENT_EXTRACT_BYTES as u64 {
                            anyhow::bail!(
                                ".torrent file exceeds {} byte extraction limit",
                                monarr_core::MAX_TORRENT_EXTRACT_BYTES
                            );
                        }
                        let raw = monarr_core::Zeroizing::new(std::fs::read(&path)?);
                        let b64 = monarr_core::encode_torrent_bytes_base64(&raw)?;
                        serde_json::json!({
                            "torrent_base64": b64.as_str(),
                            "key": key,
                            "label": label,
                            "overwrite": true,
                        })
                    } else if announce_url_stdin {
                        let url_val = monarr_core::Zeroizing::new(read_secret_input(
                            "announce_url",
                            !std::io::stdin().is_terminal(),
                        )?);
                        serde_json::json!({
                            "announce_url": url_val.as_str(),
                            "key": key,
                            "label": label,
                            "overwrite": true,
                        })
                    } else if from_transfers {
                        serde_json::json!({
                            "from_transfers": true,
                            "tracker": tracker,
                            "info_hash": info_hash,
                            "key": key,
                            "label": label,
                            "overwrite": overwrite,
                        })
                    } else {
                        anyhow::bail!(
                            "specify one source: `--torrent <PATH>`, `--announce-url-stdin`, or `--from-transfers`"
                        );
                    };
                    let res = rt.secrets_extract_passkey(payload).await?;
                    println!("{}", serde_json::to_string_pretty(&res)?);
                }
            }
            Ok(())
        }
        Commands::CrossSeedBtnHashes {
            hashes,
            tracker,
            limit,
        } => {
            #[cfg(feature = "crossseed")]
            {
                let cfg = MonarrConfig::load_or_default(&cli.config)?;
                let rt = MonarrRuntime::build(cfg).await?;
                let report = if !hashes.is_empty() {
                    rt.crossseed.lookup_btn_hashes(&hashes).await?
                } else {
                    rt.crossseed
                        .scan_local_transfers_against_btn(tracker.as_deref(), limit)
                        .await?
                };
                println!("{}", serde_json::to_string_pretty(&report)?);
                Ok(())
            }
            #[cfg(not(feature = "crossseed"))]
            {
                let _ = (hashes, tracker, limit);
                anyhow::bail!("'crossseed' Cargo feature is not compiled in this binary");
            }
        }
        Commands::Db { action } => {
            let cfg = MonarrConfig::load_or_default(&cli.config)?;
            let db_path = cfg.resolved_db_path();
            let db = monarr_db::Database::open(&db_path)?;
            match action {
                DbCommands::Check { full } => {
                    let rows = if full {
                        db.integrity_check().await?
                    } else {
                        db.quick_check().await?
                    };
                    let ok = rows.len() == 1 && rows[0].eq_ignore_ascii_case("ok");
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&serde_json::json!({
                            "db_path": db_path,
                            "mode": if full { "integrity_check" } else { "quick_check" },
                            "ok": ok,
                            "results": rows,
                        }))?
                    );
                    if !ok {
                        anyhow::bail!("SQLite check reported issues");
                    }
                }
                DbCommands::Checkpoint => {
                    let (busy, log, checkpointed) = db.checkpoint_truncate().await?;
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&serde_json::json!({
                            "db_path": db_path,
                            "busy": busy,
                            "log_frames": log,
                            "checkpointed_frames": checkpointed,
                        }))?
                    );
                }
                DbCommands::Backup { output } => {
                    db.backup_into(&output).await?;
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&serde_json::json!({
                            "db_path": db_path,
                            "backup_path": output,
                            "ok": true,
                        }))?
                    );
                }
            }
            Ok(())
        }
        Commands::Transition { action } => {
            let cfg = MonarrConfig::load_or_default(&cli.config)?;
            let rt = MonarrRuntime::build(cfg).await?;
            let out = match action {
                TransitionCommands::Status => rt.transition_status().await?,
                TransitionCommands::Discover {
                    roots,
                    compose,
                    docker_socket,
                    no_localhost,
                    remote,
                } => {
                    let remote_apps: Vec<serde_json::Value> = remote
                        .into_iter()
                        .filter_map(|spec| {
                            let (k, u) = spec.split_once('=')?;
                            Some(serde_json::json!({ "kind": k.trim(), "url": u.trim() }))
                        })
                        .collect();
                    rt.transition_discover(serde_json::json!({
                        "search_roots": roots,
                        "compose_files": compose,
                        "docker_socket": docker_socket,
                        "probe_localhost": !no_localhost,
                        "use_default_paths": true,
                        "remote_apps": remote_apps,
                    }))
                    .await?
                }
                TransitionCommands::Shadow {
                    write_config,
                    apply,
                } => {
                    let mut res = rt
                        .transition_shadow_sync(serde_json::json!({
                            "dry_run": !apply,
                        }))
                        .await?;
                    if apply {
                        if let Some(path) = write_config {
                            let art = rt.transition_artifacts().await?;
                            let toml_s =
                                art.get("monarr_toml").and_then(|v| v.as_str()).ok_or_else(
                                    || anyhow::anyhow!("transition artifacts missing monarr_toml"),
                                )?;
                            let written = write_cli_monarr_toml(&path, toml_s)?;
                            if let Some(obj) = res.as_object_mut() {
                                obj.insert("wrote_config_file".into(), serde_json::json!(written));
                            }
                        }
                    }
                    res
                }
                TransitionCommands::Parity => rt.transition_parity().await?,
                TransitionCommands::Cutover {
                    domains,
                    compat_shims,
                    migrate_transfers,
                    apply,
                } => {
                    let flat_domains: Vec<String> = domains
                        .into_iter()
                        .flat_map(|d| {
                            d.split(',')
                                .map(|s| s.trim().to_string())
                                .filter(|s| !s.is_empty())
                                .collect::<Vec<_>>()
                        })
                        .collect();
                    rt.transition_cutover(serde_json::json!({
                        "domains": flat_domains,
                        "enable_compat_shims": compat_shims,
                        "migrate_non_whitelist_transfers": migrate_transfers,
                        "dry_run": !apply,
                    }))
                    .await?
                }
                TransitionCommands::Rollback { snapshot, apply } => {
                    rt.transition_rollback(serde_json::json!({
                        "snapshot_id": snapshot,
                        "dry_run": !apply,
                    }))
                    .await?
                }
                TransitionCommands::Artifacts { out_dir } => {
                    let art = rt.transition_artifacts().await?;
                    if let Some(dir) = out_dir {
                        std::fs::create_dir_all(&dir)?;
                        if let Some(toml_s) = art.get("monarr_toml").and_then(|v| v.as_str()) {
                            std::fs::write(dir.join("monarr.toml"), toml_s)?;
                        }
                        if let Some(comp_s) = art.get("docker_compose_yml").and_then(|v| v.as_str())
                        {
                            std::fs::write(dir.join("docker-compose.monarr.yml"), comp_s)?;
                        }
                        if let Some(caddy_s) = art.get("caddy_snippet").and_then(|v| v.as_str()) {
                            std::fs::write(dir.join("Caddyfile.monarr"), caddy_s)?;
                        }
                        if let Some(nginx_s) = art.get("nginx_snippet").and_then(|v| v.as_str()) {
                            std::fs::write(dir.join("nginx.monarr.conf"), nginx_s)?;
                        }
                        if let Some(traefik_s) = art.get("traefik_snippet").and_then(|v| v.as_str())
                        {
                            std::fs::write(dir.join("traefik.monarr.yml"), traefik_s)?;
                        }
                    }
                    art
                }
                TransitionCommands::Run {
                    roots,
                    compose,
                    write_config,
                    apply,
                } => {
                    let disc = rt
                        .transition_discover(serde_json::json!({
                            "search_roots": roots,
                            "compose_files": compose,
                            "probe_localhost": true,
                            "use_default_paths": true,
                        }))
                        .await?;
                    let mut shadow = rt
                        .transition_shadow_sync(serde_json::json!({
                            "dry_run": !apply,
                        }))
                        .await?;
                    if apply {
                        if let Some(path) = write_config {
                            let art = rt.transition_artifacts().await?;
                            let toml_s =
                                art.get("monarr_toml").and_then(|v| v.as_str()).ok_or_else(
                                    || anyhow::anyhow!("transition artifacts missing monarr_toml"),
                                )?;
                            let written = write_cli_monarr_toml(&path, toml_s)?;
                            if let Some(obj) = shadow.as_object_mut() {
                                obj.insert("wrote_config_file".into(), serde_json::json!(written));
                            }
                        }
                    }
                    let parity = rt.transition_parity().await?;
                    serde_json::json!({
                        "discovery": disc,
                        "shadow_sync": shadow,
                        "parity": parity,
                        "next_step": "Review parity scorecard above, then run `monarr transition cutover` (dry-run) or `--apply` when ready."
                    })
                }
            };
            println!("{}", serde_json::to_string_pretty(&out)?);
            Ok(())
        }
        Commands::Feeds { action } => {
            let cfg = MonarrConfig::load_or_default(&cli.config)?;
            let rt = MonarrRuntime::build(cfg).await?;
            let out = match action {
                FeedsCommands::ImportYtdlSub {
                    file,
                    tvdl,
                    scan_existing,
                    archive_dir,
                    apply,
                } => {
                    let config_yaml = tokio::fs::read_to_string(&file).await?;
                    let subscriptions_yaml = match tvdl {
                        Some(p) => tokio::fs::read_to_string(&p).await?,
                        None => String::new(),
                    };
                    rt.youtube_import_ytdl_sub(serde_json::json!({
                        "config_yaml": config_yaml,
                        "subscriptions_yaml": subscriptions_yaml,
                        "scan_existing_root": scan_existing,
                        "archive_dir": archive_dir,
                        "dry_run": !apply,
                    }))
                    .await?
                }
                FeedsCommands::Presets => rt.youtube_list_presets().await?,
                FeedsCommands::Rss {
                    feed_id,
                    poll,
                    action,
                } => match action {
                    Some(RssFeedCommands::Add {
                        url,
                        title,
                        preset_id,
                        dry_run,
                    }) => {
                        rt.rss_add_feed(serde_json::json!({
                            "feed_url": url,
                            "title": title,
                            "preset_id": preset_id,
                            "dry_run": dry_run,
                        }))
                        .await?
                    }
                    None => {
                        if let Some(id) = poll {
                            rt.rss_poll_feed(&id).await?
                        } else if let Some(id) = feed_id {
                            rt.rss_list_items(&id, None).await?
                        } else {
                            rt.rss_list_feeds().await?
                        }
                    }
                },
            };
            println!("{}", serde_json::to_string_pretty(&out)?);
            Ok(())
        }
        Commands::Collections { action } => {
            let cfg = MonarrConfig::load_or_default(&cli.config)?;
            let rt = MonarrRuntime::build(cfg).await?;
            let out = match action {
                CollectionsCommands::ImportYaml { file, apply } => {
                    let yaml = tokio::fs::read_to_string(&file).await?;
                    rt.kometa_import_yaml(&yaml, !apply).await?
                }
                CollectionsCommands::Sync { apply, rule_ids } => {
                    let rules_opt = if rule_ids.is_empty() {
                        None
                    } else {
                        Some(rule_ids)
                    };
                    if apply {
                        rt.kometa_sync_plex(serde_json::json!({
                            "dry_run": false,
                            "rule_ids": rules_opt,
                        }))
                        .await?
                    } else {
                        rt.kometa_dry_run(rules_opt).await?
                    }
                }
                CollectionsCommands::OverlaysApply { item_id, apply } => {
                    rt.kometa_overlay_apply(serde_json::json!({
                        "catalog_item_id": item_id,
                        "dry_run": !apply,
                    }))
                    .await?
                }
                CollectionsCommands::OverlaysReset { item_id } => {
                    rt.kometa_overlay_reset(item_id.as_deref()).await?
                }
            };
            println!("{}", serde_json::to_string_pretty(&out)?);
            Ok(())
        }
        Commands::Policy { action } => {
            let cfg = MonarrConfig::load_or_default(&cli.config)?;
            let rt = MonarrRuntime::build(cfg).await?;
            let out = match action {
                PolicyCommands::ImportYaml { file, apply } => {
                    let yaml = tokio::fs::read_to_string(&file).await?;
                    rt.import_recyclarr_yaml(&yaml, !apply).await?
                }
            };
            println!("{}", serde_json::to_string_pretty(&out)?);
            Ok(())
        }
        Commands::CrossSeed { action } => {
            let cfg = MonarrConfig::load_or_default(&cli.config)?;
            let rt = MonarrRuntime::build(cfg).await?;
            let out = match action {
                CrossSeedCommands::Search {
                    apply,
                    limit,
                    tracker,
                } => {
                    rt.crossseed_search_scan(serde_json::json!({
                        "dry_run": !apply,
                        "limit": limit,
                        "tracker": tracker,
                    }))
                    .await?
                }
            };
            println!("{}", serde_json::to_string_pretty(&out)?);
            Ok(())
        }
        Commands::Guardian { action } => {
            let cfg = MonarrConfig::load_or_default(&cli.config)?;
            let rt = MonarrRuntime::build(cfg).await?;
            let out = match action {
                GuardianCommands::Audit => rt.guardian_audit().await?,
            };
            println!("{}", serde_json::to_string_pretty(&out)?);
            Ok(())
        }
    }
}

fn read_secret_input(key: &str, from_stdin: bool) -> Result<String> {
    use std::io::{IsTerminal as _, Read as _, Write as _};

    if from_stdin {
        let mut buf = String::new();
        std::io::stdin().read_to_string(&mut buf)?;
        let trimmed = buf.trim().to_string();
        if trimmed.is_empty() {
            anyhow::bail!("stdin provided an empty secret value for '{key}'");
        }
        return Ok(trimmed);
    }

    if !std::io::stdin().is_terminal() {
        anyhow::bail!(
            "stdin is not an interactive terminal; pass `--from-stdin` to set secret '{key}' cleanly"
        );
    }

    struct EchoGuard(bool);
    impl Drop for EchoGuard {
        fn drop(&mut self) {
            if self.0 {
                let _ = std::process::Command::new("stty")
                    .arg("echo")
                    .stdin(std::process::Stdio::inherit())
                    .status();
                eprintln!();
            }
        }
    }

    let stty_ok = std::process::Command::new("stty")
        .arg("-echo")
        .stdin(std::process::Stdio::inherit())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !stty_ok {
        anyhow::bail!(
            "hidden TTY echo is unavailable (`stty -echo` failed); pass `--from-stdin` instead"
        );
    }
    let _guard = EchoGuard(true);
    eprint!("Enter secret value for '{key}' (input hidden): ");
    let _ = std::io::stderr().flush();

    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    let trimmed = line.trim().to_string();
    if trimmed.is_empty() {
        anyhow::bail!("empty secret value entered for '{key}'");
    }
    Ok(trimmed)
}

async fn import_btn_from_prowlarr(
    rt: &MonarrRuntime,
    dry_run: bool,
    verify: bool,
) -> Result<serde_json::Value> {
    let prowlarr = {
        let cfg = rt.config.read().await;
        cfg.arr_sync
            .iter()
            .find(|s| s.enabled && s.kind == monarr_core::config::ArrAppKind::Prowlarr)
            .cloned()
    }
    .ok_or_else(|| anyhow::anyhow!("no enabled Prowlarr source configured in [arr_sync]"))?;

    let base = prowlarr.url.trim_end_matches('/');
    let endpoint = format!("{base}/api/v1/indexer");
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .user_agent("Monarr/0.1.0")
        .build()?;
    let resp = http
        .get(&endpoint)
        .header("X-Api-Key", prowlarr.api_key.expose_secret())
        .send()
        .await
        .map_err(|e| {
            anyhow::anyhow!(
                "failed querying Prowlarr indexers ({}): {}",
                monarr_core::redact_url_secrets(&endpoint),
                e
            )
        })?;
    if !resp.status().is_success() {
        anyhow::bail!(
            "Prowlarr returned HTTP {} for /api/v1/indexer",
            resp.status()
        );
    }
    let items: Vec<serde_json::Value> = resp.json().await?;
    let mut matched: Option<(String, String)> = None;
    for item in items {
        let name = item
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        let impl_name = item
            .get("implementation")
            .or_else(|| item.get("implementationName"))
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        let is_btn = |s: &str| {
            let l = s.to_ascii_lowercase();
            l.contains("broadcasthe")
                || l.split(|c: char| !c.is_ascii_alphanumeric())
                    .any(|tok| tok == "btn")
        };
        if !is_btn(name) && !is_btn(impl_name) {
            continue;
        }
        let api_key = item
            .get("fields")
            .and_then(|v| v.as_array())
            .and_then(|fields| {
                fields.iter().find_map(|f| {
                    let fname = f.get("name").and_then(|v| v.as_str())?;
                    if fname.eq_ignore_ascii_case("apiKey") {
                        f.get("value")
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(ToOwned::to_owned)
                    } else {
                        None
                    }
                })
            });
        if let Some(key_val) = api_key {
            matched = Some((name.to_string(), key_val));
            break;
        }
    }

    let Some((prowlarr_name, raw_key)) = matched else {
        anyhow::bail!("BroadcastheNet indexer or non-empty apiKey field was not found in Prowlarr");
    };
    if is_masked_secret_placeholder(&raw_key) {
        anyhow::bail!(
            "Prowlarr ({prowlarr_name}) returned a masked placeholder instead of the raw BTN key (`privacy: apiKey` redaction); enter `btn.api_key` directly via the Web UI Secrets Vault (/#config -> Set Secret -> Save & Test) or `monarr secrets set btn.api_key --verify`"
        );
    }
    let hint = monarr_core::mask_secret_hint(&raw_key);
    if dry_run {
        return Ok(serde_json::json!({
            "status": "dry_run",
            "found": true,
            "prowlarr_indexer": prowlarr_name,
            "key": "btn.api_key",
            "hint": hint,
        }));
    }

    let mut stored = rt
        .secrets_set(
            "btn.api_key",
            serde_json::json!({
                "value": raw_key,
                "verify": verify,
            }),
        )
        .await?;
    if let Some(obj) = stored.as_object_mut() {
        obj.insert(
            "prowlarr_indexer".to_string(),
            serde_json::Value::String(prowlarr_name),
        );
    }
    Ok(stored)
}

fn is_masked_secret_placeholder(val: &str) -> bool {
    let trimmed = val.trim();
    if trimmed.is_empty() {
        return true;
    }
    if trimmed.chars().all(|c| matches!(c, '*' | '•' | '·' | '.')) {
        return true;
    }
    let upper = trimmed.to_ascii_uppercase();
    upper.starts_with("[REDACTED") || upper == "REDACTED"
}

fn write_cli_monarr_toml(path: &std::path::Path, content: &str) -> Result<String> {
    let raw = path.to_string_lossy();
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        anyhow::bail!("--write-config path must not be empty");
    }
    let clean_path = std::path::Path::new(trimmed);
    let is_toml = clean_path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("toml"));
    if !is_toml {
        anyhow::bail!(
            "--write-config path '{}' must end with .toml",
            clean_path.display()
        );
    }
    if let Ok(meta) = std::fs::symlink_metadata(clean_path) {
        if meta.file_type().is_symlink() {
            anyhow::bail!(
                "refusing to write config through symlink '{}'",
                clean_path.display()
            );
        }
    }
    if let Some(parent) = clean_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    std::fs::write(clean_path, content)?;
    Ok(clean_path.display().to_string())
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
    use super::is_masked_secret_placeholder;

    #[test]
    fn rejects_masked_prowlarr_placeholders_and_accepts_real_keys() {
        assert!(is_masked_secret_placeholder(""));
        assert!(is_masked_secret_placeholder("********"));
        assert!(is_masked_secret_placeholder("••••••••"));
        assert!(is_masked_secret_placeholder("[REDACTED]"));
        assert!(is_masked_secret_placeholder("REDACTED"));
        assert!(!is_masked_secret_placeholder(
            "0123456789abcdef0123456789abcdef"
        ));
    }
}
