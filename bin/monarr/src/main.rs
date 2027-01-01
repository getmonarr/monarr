mod auto_triage;
#[cfg(unix)]
mod container;
#[cfg(unix)]
mod ecosystem;
#[cfg(feature = "edge")]
mod edge;
mod email;
mod email_template;
#[cfg(feature = "mediaserver")]
mod external_library;
mod globe;
mod healthcheck;
mod helper_check;
#[cfg(feature = "media-music")]
mod lidarr_preview;
mod local_status;
#[cfg(feature = "mcp")]
mod mcp_remote;
#[cfg(any(
    feature = "mediaserver",
    feature = "media-books",
    feature = "media-illustrated"
))]
mod offline_input;
#[cfg(feature = "media-books")]
mod readarr_preview;
#[cfg(all(unix, feature = "reader-check"))]
mod reader_check;
#[cfg(any(feature = "media-books", feature = "media-illustrated"))]
mod reader_delivery;
mod remux;
mod runtime;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod snapshot;
#[cfg(feature = "native-speech")]
mod speech;
#[cfg(target_os = "linux")]
mod supervisor;
#[cfg(feature = "swarm")]
mod swarm_cli;
mod terminal;
#[cfg(feature = "bt-external")]
mod transfer_check;
mod transition;
#[cfg(all(
    feature = "bt-external",
    any(feature = "media-tv", feature = "media-movies")
))]
mod tv_check;
#[cfg(target_os = "linux")]
mod worker_limits;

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
    /// Connect to standalone services through the running Monarr daemon.
    #[cfg(unix)]
    Ecosystem {
        #[command(subcommand)]
        action: ecosystem::Action,
    },
    /// Copy tracks to MP4 or MKV without decoding or replacing the source.
    Remux { input: PathBuf, output: PathBuf },
    /// Fully decode recorded audio and video in Rust and print a JSON summary.
    MediaVerify { input: PathBuf },
    /// Validate one bound audiobook or compute the compressed Matroska audio digest.
    #[cfg(unix)]
    #[command(hide = true)]
    MediaEvidence {
        #[arg(value_parser = ["mp3", "m4b", "mkv"])]
        kind: String,
    },
    /// Encode the first video, copying the other selected tracks, to MP4 or MKV.
    MediaTranscode {
        input: PathBuf,
        output: PathBuf,
        #[arg(long, default_value = "h264", value_parser = ["h264", "hevc", "av1", "vp9", "copy"])]
        codec: String,
        #[arg(long)]
        quality: Option<u8>,
        #[arg(long)]
        preset: Option<String>,
        /// Convert tagged BT.2020 PQ or HLG video to SDR H.264.
        #[arg(long)]
        tone_map: bool,
        /// Retain these zero-based input stream indices in source order.
        #[arg(long, value_delimiter = ',')]
        streams: Vec<usize>,
        #[arg(long, hide = true)]
        container: Option<String>,
    },
    /// Export mono speech (.wav), stereo AAC (.aac) or all-intra video (.h264).
    MediaExport {
        input: PathBuf,
        output: PathBuf,
        #[arg(long)]
        audio_track: Option<usize>,
    },
    /// Inspect one local Calibre record through a read-only SQLite connection.
    #[cfg(feature = "media-books")]
    CalibreInspect { library: PathBuf, book_id: u64 },
    #[cfg(feature = "native-speech")]
    #[command(hide = true)]
    SpeechWorker { model: PathBuf, language: String },
    /// Check the local daemon's /readyz endpoint using the MONARR_BIND port.
    Healthcheck,
    /// Run the pure-Rust Monarr edge reverse proxy (never opens SQLite).
    #[cfg(feature = "edge")]
    Edge {
        /// Override [edge].bind_addr (e.g. 0.0.0.0:443)
        #[arg(long)]
        bind: Option<String>,
        /// Override [edge].upstream_url (e.g. http://127.0.0.1:8787)
        #[arg(long)]
        upstream: Option<String>,
        /// Override [edge.tls].cert_path (PEM certificate chain)
        #[arg(long)]
        tls_cert: Option<PathBuf>,
        /// Override [edge.tls].key_path (PEM private key)
        #[arg(long)]
        tls_key: Option<PathBuf>,
        /// Override [edge].http_redirect_bind (plain HTTP 308 redirect to HTTPS)
        #[arg(long)]
        http_redirect_bind: Option<String>,
        /// Validate [edge] config, TLS PEM files, and CAPMail auth config without binding sockets
        #[arg(long)]
        check: bool,
    },
    #[cfg(all(unix, feature = "usenet"))]
    #[command(hide = true)]
    UsenetWorker {
        #[arg(long)]
        healthcheck: bool,
    },
    #[cfg(all(target_os = "linux", feature = "archive"))]
    #[command(hide = true)]
    ArchiveSandboxProbe {
        #[arg(long)]
        repair: bool,
    },
    #[cfg(all(unix, feature = "archive"))]
    #[command(hide = true)]
    UsenetArchive {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, num_args = 1..)]
        args: Vec<String>,
    },
    #[cfg(all(unix, feature = "usenet"))]
    #[command(hide = true)]
    UsenetPar2 {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, num_args = 1..)]
        args: Vec<String>,
    },
    /// Run the unified Monarr daemon (enabled modules + Web UI/API + HTTP MCP + MediaServer)
    Serve {
        /// Optional override for web server bind address (e.g. 0.0.0.0:8787)
        #[arg(long)]
        bind: Option<String>,
        /// Leave interrupted duplicate cleanup on hold until an administrator chooses Check files again
        #[cfg(all(feature = "guardian", feature = "media-tv"))]
        #[arg(long, env = "MONARR_DEFER_CLEANUP_RECOVERY")]
        defer_cleanup_recovery: bool,
    },
    /// Run native Model Context Protocol (MCP) server over stdio for agentic control
    Mcp,
    /// Connect a local stdio MCP observer to an existing daemon without opening its database
    #[cfg(feature = "mcp")]
    McpRemote {
        #[arg(long)]
        endpoint: url::Url,
        #[arg(long)]
        credential_file: PathBuf,
        /// For old private LAN installations only. Check the grant locally and never send the token.
        #[arg(long)]
        legacy_lan: bool,
    },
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
    /// Read-only SABnzbd or NZBGet views of native jobs via local IPC or a transfers snapshot
    #[cfg(feature = "usenet")]
    UsenetCompat {
        #[arg(long, value_parser = ["sabnzbd", "nzbget"])]
        client: String,
        #[arg(long, value_parser = ["queue", "listgroups", "history"])]
        view: String,
        /// Read the JSON output of monarr transfers from stdin, without loading config
        #[arg(long)]
        stdin: bool,
    },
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
    /// Non-destructively import catalog items or redacted indexers from a detached Sonarr, Radarr, or Prowlarr JSON snapshot
    ImportArr {
        /// Source app kind: sonarr | radarr | prowlarr
        #[arg(long)]
        kind: String,
        /// Path to a detached local JSON array snapshot (bounded 16 MiB regular file, no live HTTP)
        #[arg(long)]
        snapshot: PathBuf,
        /// Persist imported catalog items into Monarr's DB (omit for safe dry-run)
        #[arg(long)]
        apply: bool,
    },
    /// Strictly offline, in-memory Sonarr or Radarr library review under an explicit local library root
    ReviewVideo {
        /// Source app kind: sonarr | radarr
        #[arg(long, value_parser = ["sonarr", "radarr"])]
        kind: String,
        /// Path to a detached local JSON snapshot file
        #[arg(long)]
        snapshot: PathBuf,
        /// Existing local library root directory
        #[arg(long)]
        root: PathBuf,
    },
    /// Durable, digest-bound detached Sonarr or Radarr library migration (review, apply, reverse)
    MigrateVideo {
        #[command(subcommand)]
        action: MigrateVideoCommands,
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
        #[arg(long, default_value = "v1")]
        format: String,
        /// Explicit BitTorrent protocol version (`v1`, `v2`, or `hybrid`); enables BEP-52 when `v2` or `hybrid` is selected
        #[arg(long, value_parser = ["v1", "v2", "hybrid"])]
        protocol_version: Option<String>,
        #[arg(long)]
        allow_bep52: bool,
        #[arg(long)]
        piece_length: Option<u64>,
        #[arg(long)]
        comment: Option<String>,
        #[arg(long)]
        randomize_entropy: bool,
    },
    /// Preview or edit .torrent metadata without altering infohash unless confirmed (requires 'maker' Cargo feature)
    EditTorrent {
        input: PathBuf,
        #[arg(short, long)]
        output: Option<PathBuf>,
        #[arg(short, long)]
        announce: Vec<String>,
        #[arg(long)]
        clear_announces: bool,
        #[arg(long)]
        comment: Option<String>,
        #[arg(long)]
        clear_comment: bool,
        #[arg(long)]
        url_list: Vec<String>,
        #[arg(long)]
        created_by: Option<String>,
        #[arg(long)]
        private: Option<bool>,
        #[arg(long)]
        source: Option<String>,
        #[arg(long)]
        preview: bool,
        #[arg(long)]
        allow_infohash_change: bool,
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
    /// Inspect or update per-tracker BitTorrent backend routes (e.g. qbittorrent vs transmission)
    BtRoute {
        /// Tracker domain pattern to route (e.g. passthepopcorn.me)
        #[arg(long)]
        tracker: Option<String>,
        /// Target backend (qbittorrent | transmission | usenet)
        #[arg(long)]
        backend: Option<String>,
        /// Remove an existing tracker route
        #[arg(long)]
        remove: Option<String>,
        /// Set the default transfer backend
        #[arg(long)]
        default: Option<String>,
    },
    /// Preview a torrent handoff or stage a checked, stopped copy with --execute
    BtMigrate {
        /// Source backend (qbittorrent | transmission)
        #[arg(long, default_value = "transmission")]
        from: String,
        /// Target backend (qbittorrent | transmission)
        #[arg(long, default_value = "qbittorrent")]
        to: String,
        /// Exact client to copy from (required with --execute)
        #[arg(long, required_if_eq("execute", "true"))]
        source_instance_id: Option<String>,
        /// Exact client to stage on (required with --execute)
        #[arg(long, required_if_eq("execute", "true"))]
        target_instance_id: Option<String>,
        /// Filter by exact tracker domain (e.g. passthepopcorn.me)
        #[arg(long)]
        tracker: Option<String>,
        /// Restrict to specific info_hash(es), repeatable
        #[arg(long = "hash")]
        hashes: Vec<String>,
        /// Apply migration (omit for safe dry-run)
        #[arg(long)]
        execute: bool,
        /// Unsupported during staging. The source is retained.
        #[arg(long)]
        remove_source: bool,
        /// Unsupported during staging. Target verification is mandatory.
        #[arg(long)]
        skip_hash_check: bool,
        /// Unsupported during staging. Routing is unchanged.
        #[arg(long)]
        flip_route: bool,
    },
    /// Manage encrypted write-only credentials in the SQLite vault (never prints plaintext)
    Secrets {
        #[command(subcommand)]
        action: SecretsCommands,
    },
    /// Remove a mutation lock saved from the web page (offline: stop the daemon first)
    UnlockMutations,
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
    /// Inspect, checkpoint, migrate, or compactly back up the SQLite database using bundled SQLite
    Db {
        #[command(subcommand)]
        action: DbCommands,
    },
    /// Stop postprocess intake and verify the running daemon is idle for safe upgrade cutover
    Drain {
        /// Wait until in-flight postprocess jobs, probes, and byte verifications finish
        #[arg(long)]
        wait: bool,
        /// Maximum seconds to wait for idle drain before failing (default: 120)
        #[arg(long, default_value_t = 120)]
        timeout_secs: u64,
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
    /// Send a signed HMAC-SHA256 qBittorrent AutoRun completion webhook (secret loaded strictly from 0600 file)
    QbitHook {
        /// qBittorrent instance id configured in Monarr
        #[arg(long)]
        instance: String,
        /// AutoRun event kind: finished | added
        #[arg(long)]
        event: String,
        /// Torrent identifier / infohash (%K from qBittorrent AutoRun)
        #[arg(long = "id")]
        torrent_id: String,
        /// Optional torrent category (%L)
        #[arg(long)]
        category: Option<String>,
        /// Path to the 0600 HMAC secret file (never pass secrets as CLI flags)
        #[arg(long)]
        secret_file: Option<PathBuf>,
        /// Monarr base URL (default: http://127.0.0.1:8787)
        #[arg(long, default_value = "http://127.0.0.1:8787")]
        url: String,
    },
    /// Manage pinned bare-metal qBittorrent v5.3.1 provisioning, lifecycle, upgrades, and torrents.db backups
    Qbit {
        #[command(subcommand)]
        action: QbitCommands,
    },
    /// Read-only connectivity and storage readiness check for an existing external qBittorrent TV profile
    #[cfg(all(feature = "bt-external", feature = "media-tv"))]
    TvCheck {
        /// Exact qBittorrent instance ID configured in the profile
        #[arg(long)]
        instance: String,
        /// Read qBittorrent password override from stdin (bounded length, no echo)
        #[arg(long)]
        password_stdin: bool,
        /// Also verify TV category save path mapping and enabled Torznab TV capabilities
        #[arg(long)]
        check_sources: bool,
    },
    /// Read-only connectivity and storage readiness check for an existing external qBittorrent Movie profile
    #[cfg(all(feature = "bt-external", feature = "media-movies"))]
    MovieCheck {
        /// Exact qBittorrent instance ID configured in the profile
        #[arg(long)]
        instance: String,
        /// Read qBittorrent password override from stdin (bounded length, no echo)
        #[arg(long)]
        password_stdin: bool,
        /// Also verify Movie category save path mapping and enabled Torznab Movie capabilities
        #[arg(long)]
        check_sources: bool,
    },
    /// Optional read-only transfer qualification from one stdin JSON target (no config or writes)
    #[cfg(feature = "bt-external")]
    TransferCheck,
    /// Show built-in support, configured dependencies and the enabled FFmpeg probe (read-only)
    HelperCheck,
    /// Strictly offline, read-only preview of a bounded Lidarr JSON export (no network, DB, or writes)
    #[cfg(feature = "media-music")]
    MusicPreview {
        /// Path to a local bounded Lidarr library JSON export file
        #[arg(long)]
        input: PathBuf,
    },
    /// Strictly offline Readarr SQLite snapshot preview or private native catalog staging (no running Readarr, no live DB/config)
    #[cfg(feature = "media-books")]
    ReadarrPreview {
        /// Path to a detached Readarr SQLite snapshot file
        #[arg(long)]
        snapshot: PathBuf,
        /// Stable ASCII source instance identifier
        #[arg(long)]
        source_instance: String,
        /// Optional new private directory to stage monarr.db (omit for read-only dry-run)
        #[arg(long)]
        stage_dir: Option<PathBuf>,
    },
    /// Strictly offline, read-only EPUB or CBZ validation via an isolated worker
    #[cfg(all(unix, feature = "reader-check"))]
    ReaderCheck {
        /// Path to a local bounded EPUB or CBZ file
        #[arg(long)]
        input: PathBuf,
    },
    #[cfg(all(unix, feature = "reader-check"))]
    #[command(hide = true)]
    ReaderWorker {
        /// Archive kind: epub | cbz
        #[arg(long, value_enum)]
        kind: reader_check::ReaderKind,
        /// Optional 1-based CBZ page index to extract into private scratch
        #[arg(long)]
        extract_page: Option<u32>,
    },
    /// Inspect, scan, or refresh an opt-in external Jellyfin/Emby library scope
    #[cfg(feature = "mediaserver")]
    ExternalLibrary {
        #[command(subcommand)]
        action: external_library::ExternalLibraryCommands,
    },
    /// Inspect or deliver books and progress to opted-in Calibre, Komga or Audiobookshelf servers
    #[cfg(any(feature = "media-books", feature = "media-illustrated"))]
    ReaderDelivery(reader_delivery::ReaderDeliveryArgs),
    /// Internal isolated overlay renderer worker (reads JSON from stdin, writes JSON to stdout)
    #[command(hide = true)]
    WorkerRenderOverlay,
    /// Manage Monarr Mycelium private swarm (aliases: myc, swarm)
    #[cfg(feature = "swarm")]
    #[command(visible_aliases = ["myc", "swarm"])]
    Mycelium(swarm_cli::MyceliumArgs),
}

#[derive(Subcommand)]
enum MigrateVideoCommands {
    /// Validate a detached snapshot against the target DB and persist a digest-bound migration plan
    Review {
        /// Source app kind: sonarr | radarr
        #[arg(long, value_parser = ["sonarr", "radarr"])]
        kind: String,
        /// Existing local library root directory
        #[arg(long)]
        root: PathBuf,
        /// Path to a detached local JSON snapshot file
        #[arg(long)]
        snapshot: PathBuf,
    },
    /// Idempotently apply a reviewed migration plan bound to snapshot digest, root, and DB revision
    Apply {
        /// Reviewed plan identifier returned by `migrate-video review`
        #[arg(long)]
        plan: String,
        /// Source app kind: sonarr | radarr
        #[arg(long, value_parser = ["sonarr", "radarr"])]
        kind: String,
        /// Existing local library root directory
        #[arg(long)]
        root: PathBuf,
        /// Path to the detached local JSON snapshot file
        #[arg(long)]
        snapshot: PathBuf,
    },
    /// Reverse only unmodified migration-created rows owned by the given plan
    Reverse {
        /// Applied plan identifier to reverse
        #[arg(long)]
        plan: String,
    },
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
        #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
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
    /// Restore original posters and reset Kometa overlay state (dry-run by default; pass --apply)
    OverlaysReset {
        #[arg(long)]
        item_id: Option<String>,
        #[arg(long)]
        apply: bool,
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
enum QbitCommands {
    /// Generate hardened qBittorrent v5.3.1 (MigrationVersion=12) config & 0600 hook secret (never prints secrets)
    InitConfig {
        #[arg(long, default_value = "qbittorrent")]
        instance: String,
        #[arg(long)]
        profile_dir: Option<PathBuf>,
        #[arg(long)]
        webui_address: Option<String>,
        #[arg(long)]
        webui_port: Option<u16>,
        #[arg(long)]
        torrenting_port: Option<u16>,
        #[arg(long)]
        username: Option<String>,
        #[arg(long)]
        save_path: Option<String>,
        #[arg(long)]
        hook_enabled: bool,
        #[arg(long)]
        hook_secret_file: Option<PathBuf>,
        #[arg(long)]
        monarr_bin: Option<String>,
        #[arg(long, alias = "force")]
        overwrite: bool,
        #[arg(long)]
        dry_run: bool,
    },
    /// Download and SHA-256-verify the pinned qbittorrent-nox v5.3.1 static binary
    Install {
        #[arg(long, default_value = "qbittorrent")]
        instance: String,
        #[arg(long)]
        binary: Option<PathBuf>,
        #[arg(long)]
        lt_series: Option<String>,
        #[arg(long)]
        arch: Option<String>,
        #[arg(long)]
        dry_run: bool,
    },
    /// Start or adopt a detached bare-metal qbittorrent-nox process (survives monarr restarts)
    Start {
        #[arg(long, default_value = "qbittorrent")]
        instance: String,
        #[arg(long)]
        profile_dir: Option<PathBuf>,
        #[arg(long)]
        binary: Option<PathBuf>,
        #[arg(long)]
        webui_port: Option<u16>,
        #[arg(long)]
        torrenting_port: Option<u16>,
    },
    /// Send a single graceful SIGTERM to a managed qbittorrent-nox PID (never sends a 2nd SIGTERM; dry-run unless --apply)
    Stop {
        #[arg(long, default_value = "qbittorrent")]
        instance: String,
        #[arg(long)]
        profile_dir: Option<PathBuf>,
        #[arg(long)]
        apply: bool,
        #[arg(long)]
        dry_run: bool,
    },
    /// Print managed process status, upgrade guard decision, torrents.db health, and hook secret status
    Status {
        #[arg(long, default_value = "qbittorrent")]
        instance: String,
        #[arg(long)]
        profile_dir: Option<PathBuf>,
        #[arg(long)]
        binary: Option<PathBuf>,
        #[arg(long)]
        hook_secret_file: Option<PathBuf>,
    },
    /// Evaluate fail-closed BTN/PTP whitelist and pinned-manifest upgrade guard for a target version
    CheckUpgrade {
        #[arg(long, default_value = "qbittorrent")]
        instance: String,
        #[arg(long)]
        binary: Option<PathBuf>,
        #[arg(long, default_value = "5.3.1")]
        target_version: String,
        #[arg(long = "tracker")]
        trackers: Vec<String>,
    },
    /// Whitelist-gated binary upgrade keeping <binary>.prev for instant rollback (dry-run unless --apply)
    Upgrade {
        #[arg(long, default_value = "qbittorrent")]
        instance: String,
        #[arg(long)]
        binary: Option<PathBuf>,
        #[arg(long, default_value = "5.3.1")]
        target_version: String,
        #[arg(long)]
        lt_series: Option<String>,
        #[arg(long)]
        arch: Option<String>,
        #[arg(long = "tracker")]
        trackers: Vec<String>,
        #[arg(long)]
        apply: bool,
        #[arg(long)]
        dry_run: bool,
    },
    /// Restore <binary>.prev atomically over <binary> (dry-run unless --apply)
    Rollback {
        #[arg(long, default_value = "qbittorrent")]
        instance: String,
        #[arg(long)]
        binary: Option<PathBuf>,
        #[arg(long)]
        apply: bool,
        #[arg(long)]
        dry_run: bool,
    },
    /// Create a live consistent 0600 hot backup of torrents.db using VACUUM INTO + PRAGMA quick_check
    Backup {
        #[arg(long, default_value = "qbittorrent")]
        instance: String,
        #[arg(long)]
        profile_dir: Option<PathBuf>,
        #[arg(short, long)]
        output: Option<PathBuf>,
    },
    /// Offline VACUUM + wal_checkpoint(TRUNCATE) on torrents.db (refuses if running or <2x free space; dry-run unless --apply)
    Compact {
        #[arg(long, default_value = "qbittorrent")]
        instance: String,
        #[arg(long)]
        profile_dir: Option<PathBuf>,
        #[arg(long)]
        binary: Option<PathBuf>,
        #[arg(long)]
        apply: bool,
        #[arg(long)]
        dry_run: bool,
    },
    /// Verify installed qbittorrent-nox SHA-256 digest, --version, torrents.db schema, and 0600 hook secret
    Verify {
        #[arg(long, default_value = "qbittorrent")]
        instance: String,
        #[arg(long)]
        profile_dir: Option<PathBuf>,
        #[arg(long)]
        binary: Option<PathBuf>,
        #[arg(long)]
        lt_series: Option<String>,
        #[arg(long)]
        arch: Option<String>,
        #[arg(long)]
        sha256: Option<String>,
        #[arg(long)]
        hook_secret_file: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum DbCommands {
    /// Run PRAGMA quick_check (or full PRAGMA integrity_check with --full) strictly read-only without mutating schema
    Check {
        /// Run full B-tree / index PRAGMA integrity_check instead of quick_check
        #[arg(long)]
        full: bool,
        /// Open strictly read-only without startup quick_check (for inspecting a damaged offline DB)
        #[arg(long)]
        allow_corrupt_readonly: bool,
        /// Inspect sibling telemetry.db read-only instead of monarr.db
        #[arg(long)]
        telemetry: bool,
    },
    /// Flush WAL frames cleanly into the main database file (PRAGMA wal_checkpoint(TRUNCATE))
    Checkpoint {
        /// Target sibling telemetry.db instead of monarr.db
        #[arg(long)]
        telemetry: bool,
    },
    /// Create a compacted, zero-WAL consistent snapshot using VACUUM INTO without running pending migrations
    Backup {
        /// Destination file path for the snapshot DB
        output: PathBuf,
        /// Target sibling telemetry.db instead of monarr.db
        #[arg(long)]
        telemetry: bool,
    },
    /// Explicitly run pending offline schema migrations (creating an automatic 0600 pre-migration backup)
    Migrate,
    /// Salvage a damaged SQLite database read-only into a fresh compacted recovery copy
    Recover {
        /// Destination file path for the recovered DB (defaults to <db_path>.recovered.db)
        output: Option<PathBuf>,
        /// Optional named output path alternative (`--output <PATH>`)
        #[arg(long = "output", short = 'o', conflicts_with = "output")]
        output_flag: Option<PathBuf>,
        /// Overwrite an existing destination file (never permits overwriting the source DB)
        #[arg(long)]
        force: bool,
    },
    /// Create an offline snapshot (plaintext DB with sealed configuration) in a fresh output directory
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    Snapshot {
        /// Fresh destination directory for the snapshot (monarr.db + config.sealed.json)
        #[arg(long)]
        output: PathBuf,
        /// Path to the external vault key file
        #[arg(long)]
        key_file: PathBuf,
    },
    /// Restore an offline snapshot (plaintext DB with sealed configuration) into a fresh output directory without activating it
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    RestoreSnapshot {
        /// Source snapshot directory containing monarr.db and config.sealed.json
        #[arg(long)]
        input: PathBuf,
        /// Fresh destination directory for restored files (monarr.db + monarr.toml.recovered)
        #[arg(long)]
        output: PathBuf,
        /// Path to the external vault key file
        #[arg(long)]
        key_file: PathBuf,
    },
}

#[derive(Subcommand)]
enum SecretsCommands {
    /// List known & stored secret slots with masked hints (never prints plaintext)
    List,
    /// Encrypt and store a secret using hidden TTY input or --from-stdin
    Set {
        /// Secret slot key (e.g. btn.api_key, qbit.password, media.tmdb_api_key)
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
    /// Extract BTN API key from a detached Prowlarr indexer export JSON file and seal into vault as btn.api_key (live Prowlarr HTTP scraping is retired)
    ImportBtnFromProwlarr {
        /// Path to a detached Prowlarr /api/v1/indexer JSON export file (<= 16 MiB regular file, never a URL)
        #[arg(long)]
        from_file: Option<PathBuf>,
        /// Parse export and report masked hint without writing to the vault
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
    /// Atomically rotate the offline Vault master key (.vault.key), backing up the previous key and re-sealing all Vault-encrypted DB records with AAD verification
    RotateKey {
        /// Optional backup path for the previous vault key (defaults to <key_path>.bak)
        #[arg(long)]
        backup_path: Option<PathBuf>,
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
    /// Review open Horizon conflicts. Defaults to preview. Use --apply to write.
    Curate {
        /// Apply validated high-confidence decisions to SQLite (omit for safe dry-run)
        #[arg(long)]
        apply: bool,
        /// One-shot backend override (native | agy | claude | codex | ollama | cli | http)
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
    #[cfg(target_os = "linux")]
    if std::process::id() == 1 {
        std::process::exit(supervisor::run()?);
    }
    #[cfg(unix)]
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("container-init")) {
        return container::run(std::env::args_os().skip(2).collect());
    }
    // Reject raw Mycelium credentials before clap can echo an unexpected argument.
    #[cfg(feature = "swarm")]
    if std::env::args_os()
        .skip(1)
        .any(|a| matches!(a.to_str(), Some("mycelium" | "myc" | "swarm")))
    {
        swarm_cli::reject_cli_arg_tokens(std::env::args_os().skip(1))?;
    }
    let cli = Cli::parse();
    if let Commands::MediaTranscode {
        input,
        output,
        codec,
        quality,
        preset,
        tone_map,
        streams,
        container,
    } = &cli.command
    {
        let format = container
            .as_deref()
            .or_else(|| output.extension().and_then(|e| e.to_str()))
            .unwrap_or_default()
            .to_ascii_lowercase();
        let mut opts = monarr_probe::transcode::Options::new(codec, &format)?;
        opts.quality = *quality;
        opts.preset = preset.clone();
        opts.tone_map = *tone_map;
        opts.streams = streams.clone();
        #[cfg(unix)]
        if input == std::path::Path::new("-") && output == std::path::Path::new("-") {
            remux::limit_worker()?;
            let source = std::fs::File::from(rustix::io::dup(std::io::stdin())?);
            let mut dest = std::fs::File::from(rustix::io::dup(std::io::stdout())?);
            anyhow::ensure!(
                dest.metadata()?.is_file(),
                "transcode worker requires a seekable output"
            );
            monarr_probe::transcode::convert(source, &mut dest, &opts, || false)?;
            return Ok(());
        }
        anyhow::ensure!(
            container.is_none(),
            "output extension selects the container"
        );
        return remux::transcode(input, output, &opts);
    }
    #[cfg(unix)]
    if let Commands::MediaEvidence { kind } = &cli.command {
        remux::limit_worker()?;
        let file = std::fs::File::from(rustix::io::dup(std::io::stdin())?);
        match monarr_probe::evidence::inspect(file, kind, || false) {
            Ok(proof) => println!("{proof}"),
            Err(e) => {
                // Only a fixed refusal code can cross the worker boundary. Decoder
                // diagnostics may contain untrusted media tags or local paths.
                if let Some(err) = e.downcast_ref::<std::io::Error>() {
                    if matches!(
                        err.to_string().as_str(),
                        "chapter ends after audio stream" | "chapter ends after decoded audio"
                    ) {
                        println!("chapter_out_of_bounds");
                    }
                }
                anyhow::bail!("native media verification declined");
            }
        }
        return Ok(());
    }
    if let Commands::MediaVerify { input } = &cli.command {
        #[cfg(unix)]
        let file = if input == std::path::Path::new("-") {
            remux::limit_worker()?;
            std::fs::File::from(rustix::io::dup(std::io::stdin())?)
        } else {
            monarr_probe::regular_file_nofollow(input)?
                .ok_or_else(|| anyhow::anyhow!("refusing symlink input"))?
        };
        #[cfg(not(unix))]
        let file = monarr_probe::regular_file_nofollow(input)?
            .ok_or_else(|| anyhow::anyhow!("refusing symlink input"))?;
        let report = monarr_probe::verify::verify(file, || false)?;
        println!("{report}");
        return Ok(());
    }
    #[cfg(feature = "media-books")]
    if let Commands::CalibreInspect { library, book_id } = &cli.command {
        let record = monarr_arr::domains::reader_calibre::inspect_local_book(library, *book_id)?;
        println!("{record}");
        return Ok(());
    }
    if let Commands::MediaExport {
        input,
        output,
        audio_track,
    } = &cli.command
    {
        return remux::export(input, output, *audio_track);
    }
    if let Commands::Remux { input, output } = &cli.command {
        return remux::run(input, output);
    }
    #[cfg(feature = "native-speech")]
    if let Commands::SpeechWorker { model, language } = &cli.command {
        #[cfg(target_os = "linux")]
        worker_limits::speech(model)?;
        return speech::run(model, language);
    }
    if matches!(&cli.command, Commands::Healthcheck) {
        return healthcheck::run();
    }
    // Run the edge gateway without touching SQLite or ControlPlane so it survives daemon drains/restarts.
    #[cfg(feature = "edge")]
    if let Commands::Edge {
        bind,
        upstream,
        tls_cert,
        tls_key,
        http_redirect_bind,
        check,
    } = &cli.command
    {
        return edge::run(
            &cli.config,
            edge::EdgeCliArgs {
                bind: bind.clone(),
                upstream: upstream.clone(),
                tls_cert: tls_cert.clone(),
                tls_key: tls_key.clone(),
                http_redirect_bind: http_redirect_bind.clone(),
                check: *check,
            },
        );
    }
    // Keep confined codecs out of the Tokio runtime, settings, vault and DB.
    #[cfg(all(target_os = "linux", feature = "archive"))]
    if let Commands::ArchiveSandboxProbe { repair } = &cli.command {
        return monarr_archive::confinement::linux_sandbox_probe(*repair);
    }
    #[cfg(all(unix, feature = "archive"))]
    if let Commands::UsenetArchive { args } = &cli.command {
        return monarr_archive::archive_worker(args);
    }
    #[cfg(all(unix, feature = "usenet"))]
    match &cli.command {
        Commands::UsenetPar2 { args } => {
            // Exit code 1 is reserved for repairable damage. Fatal errors must
            // never trigger the parent's write-enabled repair pass.
            std::process::exit(monarr_archive::parity_worker(args).unwrap_or(3).into())
        }
        Commands::UsenetWorker { healthcheck } => {
            if *healthcheck {
                return Ok(monarr_usenet::worker_healthcheck()?);
            }
            return Ok(tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?
                .block_on(async {
                    let cancel = tokio_util::sync::CancellationToken::new();
                    let signal_cancel = cancel.clone();
                    let shutdown = shutdown_signal()?;
                    let signal_task = tokio::spawn(async move {
                        shutdown.await;
                        signal_cancel.cancel();
                    });
                    let res = monarr_usenet::serve_worker_with_cancel(cancel).await;
                    signal_task.abort();
                    res
                })?);
        }
        _ => {}
    }
    // Dispatch offline snapshot commands before Tokio bootstrap or config loading.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if let Commands::Db {
        action: action @ (DbCommands::Snapshot { .. } | DbCommands::RestoreSnapshot { .. }),
    } = &cli.command
    {
        match action {
            DbCommands::Snapshot { output, key_file } => {
                snapshot::create(&cli.config, output, key_file)?;
            }
            DbCommands::RestoreSnapshot {
                input,
                output,
                key_file,
            } => {
                snapshot::restore(input, output, key_file)?;
            }
            _ => unreachable!(),
        }
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "ok": true,
                "scope": "database_and_configuration",
                "activated": false,
            }))?
        );
        return Ok(());
    }
    #[cfg(feature = "media-music")]
    if let Commands::MusicPreview { input } = &cli.command {
        let out = lidarr_preview::run(input)?;
        println!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(());
    }
    #[cfg(feature = "media-books")]
    if let Commands::ReadarrPreview {
        snapshot,
        source_instance,
        stage_dir,
    } = &cli.command
    {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|_| anyhow::anyhow!("readarr-preview failed"))?;
        let out = rt.block_on(readarr_preview::run(
            snapshot,
            source_instance,
            stage_dir.as_deref(),
        ))?;
        println!(
            "{}",
            serde_json::to_string_pretty(&out)
                .map_err(|_| anyhow::anyhow!("readarr-preview failed"))?
        );
        return Ok(());
    }
    #[cfg(all(unix, feature = "reader-check"))]
    match &cli.command {
        Commands::ReaderWorker { kind, extract_page } => {
            return reader_check::run_worker(*kind, *extract_page)
        }
        Commands::ReaderCheck { input } => {
            let out = reader_check::run(input)?;
            println!("{}", serde_json::to_string_pretty(&out)?);
            return Ok(());
        }
        _ => {}
    }
    #[cfg(feature = "bt-external")]
    if matches!(&cli.command, Commands::TransferCheck) {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|_| anyhow::anyhow!("transfer-check failed"))?;
        let out = rt.block_on(transfer_check::run())?;
        println!(
            "{}",
            serde_json::to_string_pretty(&out)
                .map_err(|_| anyhow::anyhow!("transfer-check failed"))?
        );
        return Ok(());
    }
    let budget = monarr_kernel::ContainerMemoryBudget::detect();
    let workers = configured_worker_threads(budget.constrained_256m);
    let max_blocking = if budget.constrained_256m { 6 } else { 8 };
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(workers)
        .max_blocking_threads(max_blocking)
        .enable_all()
        .build()?;
    rt.block_on(async_main(cli))
}

#[cfg(feature = "media-library")]
fn sanitize_arr_import_summary(
    summary: &monarr_media::import_arr::ArrImportSummary,
) -> serde_json::Value {
    serde_json::json!({
        "source": summary.source,
        "dry_run": summary.dry_run,
        "discovered": summary.discovered,
        "imported": summary.imported,
        "items": summary.items.len(),
        "indexers": summary.indexers.len(),
    })
}

#[cfg(feature = "media-library")]
fn sanitize_video_review_summary(
    kind: monarr_media::import_arr::ArrSourceKind,
    titles: usize,
    files: usize,
    quality_profiles: usize,
) -> serde_json::Value {
    serde_json::json!({
        "kind": kind.as_str(),
        "titles": titles,
        "files": files,
        "quality_profiles": quality_profiles,
        "dry_run": true,
    })
}

#[cfg(feature = "media-library")]
fn sanitize_video_migration_review_summary(
    summary: &monarr_media::import_arr::video_migration::DetachedVideoReviewSummary,
) -> serde_json::Value {
    serde_json::json!({
        "plan_id": summary.plan_id,
        "kind": summary.kind,
        "state": summary.state,
        "source_digest": summary.source_digest,
        "local_revision_before": summary.local_revision_before,
        "planned_items": summary.planned_items,
        "skipped_existing_items": summary.skipped_existing_items,
        "planned_nodes": summary.planned_nodes,
        "planned_files": summary.planned_files,
        "planned_rules": summary.planned_rules,
        "dry_run": summary.dry_run,
    })
}

#[cfg(feature = "media-library")]
fn sanitize_video_migration_apply_summary(
    summary: &monarr_media::import_arr::video_migration::DetachedVideoApplySummary,
) -> serde_json::Value {
    serde_json::json!({
        "plan_id": summary.plan_id,
        "kind": summary.kind,
        "state": summary.state,
        "source_digest": summary.source_digest,
        "local_revision_before": summary.local_revision_before,
        "local_revision_after": summary.local_revision_after,
        "idempotent_replay": summary.idempotent_replay,
        "applied_items": summary.applied_items,
        "skipped_existing_items": summary.skipped_existing_items,
        "applied_nodes": summary.applied_nodes,
        "applied_files": summary.applied_files,
        "applied_rules": summary.applied_rules,
        "dry_run": summary.dry_run,
    })
}

#[cfg(feature = "media-library")]
fn sanitize_video_migration_reverse_summary(
    summary: &monarr_media::import_arr::video_migration::DetachedVideoReverseSummary,
) -> serde_json::Value {
    serde_json::json!({
        "plan_id": summary.plan_id,
        "kind": summary.kind,
        "state": summary.state,
        "already_reversed": summary.already_reversed,
        "reversed_count": summary.reversed_count,
        "preserved_modified": summary.preserved_modified,
        "preserved_in_use": summary.preserved_in_use,
        "local_revision_after": summary.local_revision_after,
    })
}

async fn async_main(cli: Cli) -> Result<()> {
    match cli.command {
        #[cfg(unix)]
        Commands::Ecosystem { action } => {
            let cfg = MonarrConfig::load_or_default(&cli.config)?;
            let reply = local_status::request(&cfg, local_status::LocalRequest::Ecosystem(action))
                .await?
                .ok_or_else(|| {
                    anyhow::anyhow!("start monarr serve with this configuration first")
                })?;
            println!("{}", serde_json::to_string_pretty(&reply)?);
            Ok(())
        }
        #[cfg(unix)]
        Commands::MediaEvidence { .. } => unreachable!(),
        Commands::Remux { .. }
        | Commands::MediaExport { .. }
        | Commands::MediaVerify { .. }
        | Commands::MediaTranscode { .. } => unreachable!(),
        #[cfg(feature = "media-books")]
        Commands::CalibreInspect { .. } => unreachable!(),
        #[cfg(feature = "native-speech")]
        Commands::SpeechWorker { .. } => unreachable!(),
        Commands::Healthcheck => unreachable!("readiness is checked before bootstrap"),
        #[cfg(feature = "edge")]
        Commands::Edge { .. } => unreachable!("edge gateway runs before DB bootstrap"),
        #[cfg(all(target_os = "linux", feature = "archive"))]
        Commands::ArchiveSandboxProbe { .. } => unreachable!("sandbox probe runs before bootstrap"),
        #[cfg(all(unix, feature = "archive"))]
        Commands::UsenetArchive { .. } => {
            unreachable!("worker modes are dispatched before bootstrap")
        }
        #[cfg(all(unix, feature = "usenet"))]
        Commands::UsenetWorker { .. } | Commands::UsenetPar2 { .. } => {
            unreachable!("worker modes are dispatched before bootstrap")
        }
        #[cfg(all(unix, feature = "reader-check"))]
        Commands::ReaderCheck { .. } | Commands::ReaderWorker { .. } => {
            unreachable!("reader-check modes are dispatched before bootstrap")
        }
        #[cfg(feature = "media-books")]
        Commands::ReadarrPreview { .. } => {
            unreachable!("readarr-preview mode is dispatched before bootstrap")
        }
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
            format,
            protocol_version,
            allow_bep52,
            piece_length,
            comment,
            randomize_entropy,
        } => {
            #[cfg(feature = "maker")]
            {
                let maker_cfg = MonarrConfig::load_or_default(&cli.config)
                    .map(|c| c.maker)
                    .unwrap_or_default();
                let default_created_by = if maker_cfg.created_by.trim().is_empty() {
                    format!("Monarr/{}", env!("CARGO_PKG_VERSION"))
                } else {
                    maker_cfg.created_by.trim().to_string()
                };
                let is_private = if public {
                    false
                } else {
                    maker_cfg.default_private
                };
                let is_btn = source
                    .as_deref()
                    .map(|s| s.eq_ignore_ascii_case("BTN"))
                    .unwrap_or(false)
                    || announce.iter().any(|u| {
                        u.to_ascii_lowercase().contains("landof.tv")
                            || u.to_ascii_lowercase().contains("broadcasthe.net")
                    });
                let mut opts = if is_btn && is_private {
                    monarr_maker::MakeTorrentOptions::btn_preset(
                        input.clone(),
                        announce,
                        default_created_by,
                    )
                } else {
                    monarr_maker::MakeTorrentOptions {
                        input_path: input.clone(),
                        announce_urls: announce,
                        private: is_private,
                        piece_length,
                        source_tag: source,
                        entropy: None,
                        randomize_entropy,
                        comment: comment.clone(),
                        created_by: default_created_by,
                    }
                };
                if piece_length.is_some() {
                    opts.piece_length = piece_length;
                }
                if comment.is_some() {
                    opts.comment = comment;
                }
                if randomize_entropy {
                    opts.randomize_entropy = true;
                }
                let built = if let Some(ref pv) = protocol_version {
                    match pv.as_str() {
                        "v1" => {
                            monarr_maker::build_torrent_with_format(opts, "v1", allow_bep52, true)?
                        }
                        "v2" => {
                            monarr_maker::build_torrent_v2(&monarr_maker::MakeTorrentV2Options {
                                base: opts,
                                protocol_version: monarr_maker::TorrentVersion::V2,
                                allow_bep52_experimental: true,
                                verify_after_build: true,
                            })?
                        }
                        "hybrid" => {
                            monarr_maker::build_torrent_v2(&monarr_maker::MakeTorrentV2Options {
                                base: opts,
                                protocol_version: monarr_maker::TorrentVersion::Hybrid,
                                allow_bep52_experimental: true,
                                verify_after_build: true,
                            })?
                        }
                        other => anyhow::bail!("unsupported --protocol-version '{other}'"),
                    }
                } else {
                    monarr_maker::build_torrent_with_format(opts, &format, allow_bep52, true)?
                };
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
                        "protocol_version": format!("{:?}", built.metainfo.protocol_version).to_ascii_lowercase(),
                        "info_hash_v1": built.metainfo.info_hash_v1_hex,
                        "info_hash_v2": built.metainfo.info_hash_v2_hex,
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
                let _ = (
                    input,
                    output,
                    announce,
                    source,
                    public,
                    format,
                    protocol_version,
                    allow_bep52,
                    piece_length,
                    comment,
                    randomize_entropy,
                );
                anyhow::bail!("'maker' Cargo feature is not compiled in this binary");
            }
        }
        Commands::EditTorrent {
            input,
            output,
            announce,
            clear_announces,
            comment,
            clear_comment,
            url_list,
            created_by,
            private,
            source,
            preview,
            allow_infohash_change,
        } => {
            #[cfg(feature = "maker")]
            {
                let raw = std::fs::read(&input)?;
                let opts = monarr_maker::TorrentAnnounceEditOptions {
                    announce_urls: if clear_announces {
                        Some(Vec::new())
                    } else if !announce.is_empty() {
                        Some(announce)
                    } else {
                        None
                    },
                    announce_tiers: None,
                    comment: if clear_comment {
                        Some(None)
                    } else {
                        comment.map(Some)
                    },
                    created_by: created_by.map(Some),
                    url_list: (!url_list.is_empty()).then_some(url_list),
                    set_private: private,
                    set_source_tag: source.map(Some),
                    set_name: None,
                    set_entropy: None,
                    allow_infohash_change,
                };
                if preview {
                    let diff = monarr_maker::inspect_torrent_edit_diff(&raw, &opts)?;
                    println!("{}", serde_json::to_string_pretty(&diff)?);
                    return Ok(());
                }
                let edited = monarr_maker::edit_torrent_announce(&raw, &opts)?;
                let out_path = output.unwrap_or_else(|| input.clone());
                std::fs::write(&out_path, &edited.bytes)?;
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "output": out_path,
                        "info_bytes_preserved": edited.info_bytes_preserved,
                        "infohash_changed": edited.infohash_changed,
                        "changed_info_keys": edited.changed_info_keys,
                        "original_info_hash_v1": edited.original_info_hash_v1_hex,
                        "new_info_hash_v1": edited.new_info_hash_v1_hex,
                        "original_info_hash_v2": edited.original_info_hash_v2_hex,
                        "new_info_hash_v2": edited.new_info_hash_v2_hex,
                    }))?
                );
                Ok(())
            }
            #[cfg(not(feature = "maker"))]
            {
                let _ = (
                    input,
                    output,
                    announce,
                    clear_announces,
                    comment,
                    clear_comment,
                    url_list,
                    created_by,
                    private,
                    source,
                    preview,
                    allow_infohash_change,
                );
                anyhow::bail!("'maker' Cargo feature is not compiled in this binary");
            }
        }
        Commands::HelperCheck => {
            let cfg = MonarrConfig::load_or_default(&cli.config)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&helper_check::run(&cfg).await?)?
            );
            Ok(())
        }
        Commands::Check => {
            let cfg = MonarrConfig::load_or_default(&cli.config)?;
            if let Some(status) =
                local_status::request(&cfg, local_status::LocalRequest::Check).await?
            {
                let db_healthy = status["db_healthy"].as_bool().unwrap_or(false);
                println!("{}", serde_json::to_string_pretty(&status)?);
                if !db_healthy {
                    anyhow::bail!("database health check failed: {}", status["quick_check"]);
                }
                return Ok(());
            }
            let dl_roots = cfg.storage.download_roots.clone();
            let media_roots = cfg.storage.media_roots.clone();
            let rt = MonarrRuntime::build_for_inspection(cfg).await?;
            let quick_check = rt.db.quick_check().await?;
            let db_healthy = quick_check.len() == 1 && quick_check[0].eq_ignore_ascii_case("ok");
            let mut status =
                local_status::enrich_status_json_with_probe(&rt, rt.status_json().await?).await;
            let preflight = local_status::compute_hardlink_preflight(&dl_roots, &media_roots);
            if let Some(obj) = status.as_object_mut() {
                obj.insert(
                    "hardlink_preflight".into(),
                    serde_json::Value::Array(preflight),
                );
                obj.insert("db_healthy".into(), serde_json::Value::Bool(db_healthy));
                obj.insert("quick_check".into(), serde_json::json!(quick_check));
            }
            println!("{}", serde_json::to_string_pretty(&status)?);
            let _ = rt.shutdown(std::time::Duration::from_secs(3)).await;
            if !db_healthy {
                anyhow::bail!("database health check failed: {quick_check:?}");
            }
            Ok(())
        }
        Commands::Status => {
            let cfg = MonarrConfig::load_or_default(&cli.config)?;
            if let Some(result) = local_status::query(&cfg, local_status::Query::Status).await? {
                println!("{}", serde_json::to_string_pretty(&result)?);
                return Ok(());
            }
            let rt = MonarrRuntime::build_for_inspection(cfg).await?;
            let status =
                local_status::enrich_status_json_with_probe(&rt, rt.status_json().await?).await;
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
        #[cfg(feature = "usenet")]
        Commands::UsenetCompat {
            client,
            view,
            stdin,
        } => {
            use monarr_core::config::UsenetQueueDriver;
            use std::io::Read;
            let jobs: Vec<monarr_core::TransferInfo> = if stdin {
                let mut input = Vec::new();
                const MAX_SNAPSHOT: u64 = 16 << 20;
                std::io::stdin()
                    .lock()
                    .take(MAX_SNAPSHOT + 1)
                    .read_to_end(&mut input)?;
                anyhow::ensure!(
                    input.len() <= MAX_SNAPSHOT as usize,
                    "snapshot exceeds 16 MiB"
                );
                let mut snapshot: serde_json::Value = serde_json::from_slice(&input)?;
                let rows = snapshot
                    .get_mut("transfers")
                    .ok_or_else(|| anyhow::anyhow!("missing transfers"))?
                    .take();
                serde_json::from_value(rows)?
            } else {
                let cfg = MonarrConfig::load_or_default(&cli.config)?;
                let snapshot = local_status::query(&cfg, local_status::Query::Transfers)
                    .await?
                    .ok_or_else(|| {
                        anyhow::anyhow!("no running daemon, use --stdin for an offline snapshot")
                    })?;
                serde_json::from_value(snapshot)?
            };
            let driver = match client.as_str() {
                "sabnzbd" => UsenetQueueDriver::Sabnzbd,
                "nzbget" => UsenetQueueDriver::Nzbget,
                _ => anyhow::bail!("unsupported queue client"),
            };
            let view = monarr_usenet::compat::project(driver, &view, &jobs)?;
            println!("{}", serde_json::to_string_pretty(&view)?);
            Ok(())
        }
        Commands::Transfers { q, limit } => {
            let cfg = MonarrConfig::load_or_default(&cli.config)?;
            let mut transfers =
                match local_status::query(&cfg, local_status::Query::Transfers).await? {
                    Some(result) => serde_json::from_value(result)?,
                    None => {
                        MonarrRuntime::build_for_inspection(cfg)
                            .await?
                            .list_transfers()
                            .await?
                    }
                };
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
            if let Some(result) =
                local_status::query(&cfg, local_status::Query::GuardianAudit).await?
            {
                println!("{}", serde_json::to_string_pretty(&result)?);
                return Ok(());
            }
            let rt = MonarrRuntime::build_for_inspection(cfg).await?;
            let audit = rt.guardian_audit().await?;
            println!("{}", serde_json::to_string_pretty(&audit)?);
            Ok(())
        }
        Commands::Modules => {
            let cfg = MonarrConfig::load_or_default(&cli.config)?;
            if let Some(result) = local_status::query(&cfg, local_status::Query::Modules).await? {
                println!("{}", serde_json::to_string_pretty(&result)?);
                return Ok(());
            }
            let rt = MonarrRuntime::build_for_inspection(cfg).await?;
            let modules = rt.list_modules().await;
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({ "modules": modules }))?
            );
            Ok(())
        }
        Commands::ImportArr {
            kind,
            snapshot,
            apply,
        } => {
            #[cfg(feature = "media-library")]
            {
                let src =
                    monarr_media::import_arr::ArrSourceKind::parse(&kind).ok_or_else(|| {
                        anyhow::anyhow!(
                            "unknown --kind '{kind}' (expected sonarr, radarr, or prowlarr)"
                        )
                    })?;
                let db = if apply {
                    monarr_media::import_arr::validate_arr_snapshot_file(&snapshot)
                        .await
                        .map_err(|_| anyhow::anyhow!("import-arr snapshot failed"))?;
                    let cfg = MonarrConfig::load_or_default(&cli.config)
                        .map_err(|_| anyhow::anyhow!("import-arr failed loading configuration"))?;
                    monarr_db::Database::open(&cfg.resolved_db_path())
                        .map_err(|_| anyhow::anyhow!("import-arr failed opening database"))?
                } else {
                    monarr_db::Database::open_in_memory()
                        .map_err(|_| anyhow::anyhow!("import-arr failed opening database"))?
                };
                let summary =
                    monarr_media::import_arr::import_arr_snapshot(src, &snapshot, &db, !apply)
                        .await
                        .map_err(|_| anyhow::anyhow!("import-arr snapshot failed"))?;
                let sanitized = sanitize_arr_import_summary(&summary);
                println!(
                    "{}",
                    serde_json::to_string_pretty(&sanitized)
                        .map_err(|_| anyhow::anyhow!("import-arr failed formatting summary"))?
                );
                Ok(())
            }
            #[cfg(not(feature = "media-library"))]
            {
                let _ = (kind, snapshot, apply);
                anyhow::bail!("at least one 'media-*' Cargo feature is required for import-arr");
            }
        }
        Commands::ReviewVideo {
            kind,
            snapshot,
            root,
        } => {
            #[cfg(feature = "media-library")]
            {
                use monarr_core::MediaKind;
                use monarr_media::import_arr::{video_review::VideoSnapshotReview, ArrSourceKind};

                let (src, media_kind, tv_root, movie_root) = match kind.as_str() {
                    "sonarr" => (
                        ArrSourceKind::Sonarr,
                        MediaKind::Tv,
                        Some(root.as_path()),
                        None,
                    ),
                    "radarr" => (
                        ArrSourceKind::Radarr,
                        MediaKind::Movie,
                        None,
                        Some(root.as_path()),
                    ),
                    _ => anyhow::bail!("unsupported --kind (expected sonarr or radarr)"),
                };
                let review = VideoSnapshotReview::open(tv_root, movie_root)
                    .map_err(|_| anyhow::anyhow!("review-video failed opening review"))?;
                let titles = review
                    .ingest(src, &snapshot)
                    .await
                    .map_err(|_| anyhow::anyhow!("review-video failed ingesting snapshot"))?;
                let files = review
                    .db()
                    .list_media_files_for_kind(media_kind)
                    .await
                    .map_err(|_| anyhow::anyhow!("review-video failed reading media files"))?
                    .len();
                let quality_profiles = review
                    .db()
                    .list_quality_profiles(Some(media_kind))
                    .await
                    .map_err(|_| anyhow::anyhow!("review-video failed reading quality profiles"))?
                    .len();
                let summary = sanitize_video_review_summary(src, titles, files, quality_profiles);
                println!(
                    "{}",
                    serde_json::to_string_pretty(&summary)
                        .map_err(|_| anyhow::anyhow!("review-video failed formatting summary"))?
                );
                Ok(())
            }
            #[cfg(not(feature = "media-library"))]
            {
                let _ = (kind, snapshot, root);
                anyhow::bail!("at least one 'media-*' Cargo feature is required for review-video");
            }
        }
        Commands::MigrateVideo { action } => {
            #[cfg(feature = "media-library")]
            {
                use monarr_media::import_arr::{
                    video_migration::{
                        apply_detached_video_migration, reverse_detached_video_migration,
                        review_detached_video_migration,
                    },
                    ArrSourceKind,
                };

                let cfg = MonarrConfig::load_or_default(&cli.config)
                    .map_err(|_| anyhow::anyhow!("migrate-video failed loading configuration"))?;
                if local_status::query(&cfg, local_status::Query::Status)
                    .await
                    .map_err(|_| anyhow::anyhow!("migrate-video failed checking live daemon"))?
                    .is_some()
                {
                    anyhow::bail!(
                        "cannot run migrate-video while monarr daemon is running; stop the daemon first"
                    );
                }
                let db = monarr_db::Database::open(&cfg.resolved_db_path())
                    .map_err(|_| anyhow::anyhow!("migrate-video failed opening database"))?;

                let out = match action {
                    MigrateVideoCommands::Review {
                        kind,
                        root,
                        snapshot,
                    } => {
                        let src = ArrSourceKind::parse(&kind)
                            .filter(|k| *k != ArrSourceKind::Prowlarr)
                            .ok_or_else(|| {
                                anyhow::anyhow!("unsupported --kind (expected sonarr or radarr)")
                            })?;
                        let summary = review_detached_video_migration(&db, src, &root, &snapshot)
                            .await
                            .map_err(|e| anyhow::anyhow!("migrate-video review failed: {e}"))?;
                        sanitize_video_migration_review_summary(&summary)
                    }
                    MigrateVideoCommands::Apply {
                        plan,
                        kind,
                        root,
                        snapshot,
                    } => {
                        let src = ArrSourceKind::parse(&kind)
                            .filter(|k| *k != ArrSourceKind::Prowlarr)
                            .ok_or_else(|| {
                                anyhow::anyhow!("unsupported --kind (expected sonarr or radarr)")
                            })?;
                        let summary =
                            apply_detached_video_migration(&db, &plan, src, &root, &snapshot)
                                .await
                                .map_err(|e| anyhow::anyhow!("migrate-video apply failed: {e}"))?;
                        sanitize_video_migration_apply_summary(&summary)
                    }
                    MigrateVideoCommands::Reverse { plan } => {
                        let summary = reverse_detached_video_migration(&db, &plan)
                            .await
                            .map_err(|e| anyhow::anyhow!("migrate-video reverse failed: {e}"))?;
                        sanitize_video_migration_reverse_summary(&summary)
                    }
                };
                println!(
                    "{}",
                    serde_json::to_string_pretty(&out)
                        .map_err(|_| anyhow::anyhow!("migrate-video failed formatting summary"))?
                );
                Ok(())
            }
            #[cfg(not(feature = "media-library"))]
            {
                let _ = action;
                anyhow::bail!("at least one 'media-*' Cargo feature is required for migrate-video");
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
            let out: Result<()> = async {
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
            .await;
            let _ = rt.shutdown(Duration::from_secs(5)).await;
            out
        }
        Commands::BtMigrate {
            from,
            to,
            source_instance_id,
            target_instance_id,
            tracker,
            hashes,
            execute,
            remove_source,
            skip_hash_check,
            flip_route,
        } => {
            let cfg = MonarrConfig::load_or_default(&cli.config)?;
            let rt = MonarrRuntime::build(cfg).await?;
            let out: Result<()> = async {
                let req = serde_json::json!({
                    "source_backend": from,
                    "target_backend": to,
                    "source_instance_id": source_instance_id,
                    "target_instance_id": target_instance_id,
                    "start_paused": true,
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
            .await;
            let _ = rt.shutdown(Duration::from_secs(5)).await;
            out
        }
        #[cfg(feature = "mcp")]
        Commands::McpRemote {
            endpoint,
            credential_file,
            legacy_lan,
        } => mcp_remote::serve(&cli.config, &credential_file, endpoint, legacy_lan).await,
        Commands::Mcp => {
            let cfg = MonarrConfig::load_or_default(&cli.config)?;
            init_logging(&cfg.general.log_level, cfg.general.log_json, true);
            #[cfg(feature = "mcp")]
            {
                #[cfg(unix)]
                if local_status::forward_stdio(&cfg).await? {
                    return Ok(());
                }
                let rt = MonarrRuntime::build(cfg).await?;
                let out: Result<()> = async {
                    let mcp_cfg = rt.config.read().await.mcp.clone();
                    rt.registry.require_enabled(monarr_core::ModuleId::Mcp)?;
                    let db = rt.db.clone();
                    let server = monarr_mcp::McpServer::with_config_and_db(
                        std::sync::Arc::clone(&rt)
                            as std::sync::Arc<dyn monarr_kernel::ControlPlane>,
                        mcp_cfg,
                        db,
                    );
                    server.serve_stdio().await?;
                    Ok(())
                }
                .await;
                let _ = rt.shutdown(Duration::from_secs(5)).await;
                out
            }
            #[cfg(not(feature = "mcp"))]
            {
                anyhow::bail!("'mcp' Cargo feature is not compiled in this binary");
            }
        }
        Commands::Serve {
            bind,
            #[cfg(all(feature = "guardian", feature = "media-tv"))]
            defer_cleanup_recovery,
        } => {
            let mut cfg = MonarrConfig::load_or_default(&cli.config)?;
            let bind_override = bind.or_else(|| {
                std::env::var("MONARR_BIND")
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
            });
            if let Some(ref b) = bind_override {
                cfg.web.bind_addr = b.clone();
            }
            let shutdown_timeout =
                Duration::from_secs(cfg.general.shutdown_timeout_secs.clamp(3, 16));
            init_logging(&cfg.general.log_level, cfg.general.log_json, false);
            crate::auto_triage::install_panic_capture_hook();

            let shutdown = shutdown_signal()?;
            let rt = MonarrRuntime::build_for_serve_with_bind(cfg, bind_override).await?;
            rt.registry.start_enabled().await;
            #[cfg(all(feature = "guardian", feature = "media-tv"))]
            if !defer_cleanup_recovery
                && rt.registry.is_enabled_sync(monarr_core::ModuleId::Guardian)
                && rt.registry.is_enabled_sync(monarr_core::ModuleId::MediaTv)
            {
                let runner = std::sync::Arc::clone(&rt);
                let task = tokio::spawn(async move {
                    tokio::select! {
                        _ = runner.core_cancel.cancelled() => {}
                        result = runner.reconcile_interrupted_cleanup() => match result {
                            Ok(summary) if summary["uncertain"] != 0 => tracing::warn!(
                                unresolved = summary["uncertain"].as_u64(),
                                "interrupted cleanup needs review in Library > Duplicates"
                            ),
                            Ok(_) => {}
                            Err(_) => tracing::debug!("cleanup recovery deferred until a user can check files"),
                        }
                    }
                });
                rt.register_core_task("interrupted_cleanup", task).await;
            }
            #[cfg(unix)]
            if let Err(error) = local_status::start(&rt).await {
                tracing::warn!(%error, "concurrent CLI queries unavailable");
            }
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

            shutdown.await;
            info!(
                budget_secs = shutdown_timeout.as_secs(),
                "stopping modules and saving pending changes"
            );
            let summary = rt.shutdown_for_exit(shutdown_timeout).await;
            info!(
                elapsed_ms = summary.elapsed.as_millis() as u64,
                core_tasks_drained = summary.core_tasks_drained,
                core_tasks_aborted = summary.core_tasks_aborted,
                telemetry_flushed = summary.telemetry_flushed,
                wal_busy = summary.wal_checkpoint.map(|(b, _, _)| b),
                wal_log = summary.wal_checkpoint.map(|(_, l, _)| l),
                wal_checkpointed = summary.wal_checkpoint.map(|(_, _, c)| c),
                "Monarr shutdown summary"
            );
            // On the daemon path the writers acknowledge only after a checked
            // checkpoint and close. A timeout does not prove that either finished.
            if !summary.telemetry_flushed || summary.wal_checkpoint.is_none() {
                anyhow::bail!(
                    "Monarr could not confirm database shutdown. Keep all database files together and check them before upgrading or restoring."
                );
            }
            if summary.core_tasks_aborted > 0 {
                tracing::warn!(
                    "Monarr closed both databases after some background tasks stopped early"
                );
            } else {
                info!("Monarr stopped and closed both databases");
            }
            Ok(())
        }
        Commands::Horizon { action } => {
            let cfg = MonarrConfig::load_or_default(&cli.config)?;
            let rt = MonarrRuntime::build(cfg).await?;
            let out: Result<serde_json::Value> = async {
                let val = match action {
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
                Ok(val)
            }
            .await;
            let _ = rt.shutdown(Duration::from_secs(5)).await;
            println!("{}", serde_json::to_string_pretty(&out?)?);
            Ok(())
        }
        Commands::Plex { action } => {
            let cfg = MonarrConfig::load_or_default(&cli.config)?;
            let rt = MonarrRuntime::build(cfg).await?;
            let out: Result<serde_json::Value> = async {
                let val = match action {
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
                Ok(val)
            }
            .await;
            let _ = rt.shutdown(Duration::from_secs(5)).await;
            println!("{}", serde_json::to_string_pretty(&out?)?);
            Ok(())
        }
        Commands::Metadata { action } => {
            let cfg = MonarrConfig::load_or_default(&cli.config)?;
            let rt = MonarrRuntime::build(cfg).await?;
            let out: Result<serde_json::Value> = async {
                let val = match action {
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
                Ok(val)
            }
            .await;
            let _ = rt.shutdown(Duration::from_secs(5)).await;
            println!("{}", serde_json::to_string_pretty(&out?)?);
            Ok(())
        }
        Commands::UnlockMutations => {
            let cfg = MonarrConfig::load_or_default(&cli.config)?;
            let removed =
                MonarrRuntime::release_saved_mutation_lock(&cfg.resolved_db_path()).await?;
            println!(
                "{}",
                if removed {
                    "Removed the saved mutation lock."
                } else {
                    "No saved mutation lock was found."
                }
            );
            let file_value = cfg.general.lock_runtime_mutations;
            println!(
                "{} sets general.lock_runtime_mutations = {file_value}, which applies from the next start{}.",
                cli.config.display(),
                if file_value {
                    ", so changes stay locked until you edit that file"
                } else {
                    ""
                }
            );
            Ok(())
        }
        Commands::Secrets { action } => {
            if let SecretsCommands::RotateKey { backup_path } = action {
                let cfg = MonarrConfig::load_or_default(&cli.config)?;
                let report = rotate_vault_master_key_offline(&cfg, backup_path.as_deref()).await?;
                println!("{}", serde_json::to_string_pretty(&report)?);
                return Ok(());
            }
            if let SecretsCommands::ImportBtnFromProwlarr {
                from_file: None, ..
            } = &action
            {
                return Err(retired_prowlarr_btn_import_error());
            }
            let cfg = MonarrConfig::load_or_default(&cli.config)?;
            match &action {
                SecretsCommands::List => {
                    if let Some(res) =
                        local_status::request(&cfg, local_status::LocalRequest::SecretsList).await?
                    {
                        println!("{}", serde_json::to_string_pretty(&res)?);
                        return Ok(());
                    }
                }
                SecretsCommands::Set {
                    key,
                    label,
                    from_stdin,
                    verify,
                } => {
                    let validated_key = monarr_core::validate_secret_key(key)?;
                    let secret_val = read_secret_input(&validated_key, *from_stdin)?;
                    let payload = serde_json::json!({
                        "value": secret_val.as_str(),
                        "label": label,
                        "verify": verify,
                    });
                    if let Some(res) = local_status::request(
                        &cfg,
                        local_status::LocalRequest::SecretsSet {
                            key: validated_key.clone(),
                            payload: payload.clone(),
                        },
                    )
                    .await?
                    {
                        println!("{}", serde_json::to_string_pretty(&res)?);
                        return Ok(());
                    }
                    let rt = MonarrRuntime::build_for_local_secrets(cfg).await?;
                    let res = rt.secrets_set(&validated_key, payload).await;
                    let _ = rt.shutdown(Duration::from_secs(5)).await;
                    let res = res?;
                    println!("{}", serde_json::to_string_pretty(&res)?);
                    return Ok(());
                }
                SecretsCommands::Delete { key } => {
                    if let Some(res) = local_status::request(
                        &cfg,
                        local_status::LocalRequest::SecretsDelete { key: key.clone() },
                    )
                    .await?
                    {
                        println!("{}", serde_json::to_string_pretty(&res)?);
                        return Ok(());
                    }
                }
                _ => {}
            }
            let rt = if secrets_action_uses_local_runtime(&action) {
                MonarrRuntime::build_for_local_secrets(cfg).await?
            } else {
                MonarrRuntime::build(cfg).await?
            };
            let out: Result<()> = async {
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
                                "value": secret_val.as_str(),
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
                SecretsCommands::ImportBtnFromProwlarr {
                    from_file,
                    dry_run,
                    verify,
                } => {
                    let out = import_btn_from_prowlarr(&rt, from_file.as_deref(), dry_run, verify)
                        .await?;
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
                        build_extract_passkey_payload(
                            "torrent_base64",
                            serde_json::Value::String(b64.to_string()),
                            key,
                            label,
                            overwrite,
                        )
                    } else if announce_url_stdin {
                        let url_val =
                            read_secret_input("announce_url", !std::io::stdin().is_terminal())?;
                        build_extract_passkey_payload(
                            "announce_url",
                            serde_json::Value::String(url_val.as_str().to_string()),
                            key,
                            label,
                            overwrite,
                        )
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
                SecretsCommands::RotateKey { .. } => {
                    unreachable!("RotateKey is dispatched offline before MonarrRuntime startup");
                }
                }
                Ok(())
            }
            .await;
            let _ = rt.shutdown(Duration::from_secs(5)).await;
            out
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
                let out: Result<()> = async {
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
                .await;
                let _ = rt.shutdown(Duration::from_secs(5)).await;
                out
            }
            #[cfg(not(feature = "crossseed"))]
            {
                let _ = (hashes, tracker, limit);
                anyhow::bail!("'crossseed' Cargo feature is not compiled in this binary");
            }
        }
        Commands::Drain { wait, timeout_secs } => {
            let cfg = MonarrConfig::load_or_default(&cli.config)?;
            let started = std::time::Instant::now();
            let timeout = Duration::from_secs(timeout_secs.max(1));
            loop {
                match local_status::request(
                    &cfg,
                    local_status::LocalRequest::Drain { stop_intake: true },
                )
                .await?
                {
                    None => {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&serde_json::json!({
                                "daemon_running": false,
                                "idle": true,
                                "ready_for_cutover": true,
                                "elapsed_ms": started.elapsed().as_millis() as u64,
                            }))?
                        );
                        return Ok(());
                    }
                    Some(mut report) => {
                        let ready = report["ready_for_cutover"].as_bool().unwrap_or(false);
                        if let Some(obj) = report.as_object_mut() {
                            obj.insert(
                                "elapsed_ms".into(),
                                serde_json::json!(started.elapsed().as_millis() as u64),
                            );
                        }
                        if ready || !wait {
                            println!("{}", serde_json::to_string_pretty(&report)?);
                            if !ready {
                                anyhow::bail!(
                                    "runtime has in-flight work; re-run with `--wait` or wait for active work to drain"
                                );
                            }
                            return Ok(());
                        }
                        if started.elapsed() >= timeout {
                            println!("{}", serde_json::to_string_pretty(&report)?);
                            anyhow::bail!(
                                "runtime did not become idle within {}s drain timeout",
                                timeout.as_secs()
                            );
                        }
                        tokio::time::sleep(Duration::from_millis(200)).await;
                    }
                }
            }
        }
        Commands::Db { action } => {
            let cfg = MonarrConfig::load_or_default(&cli.config)?;
            let main_db_path = cfg.resolved_db_path();
            let resolve_target_db = |telemetry: bool| -> PathBuf {
                if telemetry {
                    if main_db_path
                        .file_name()
                        .is_some_and(|n| n == "telemetry.db")
                    {
                        main_db_path.clone()
                    } else {
                        monarr_db::TelemetryDb::sibling_path(&main_db_path)
                    }
                } else {
                    main_db_path.clone()
                }
            };
            match action {
                DbCommands::Check {
                    full,
                    allow_corrupt_readonly,
                    telemetry,
                } => {
                    if !allow_corrupt_readonly {
                        if let Some(res) = local_status::request(
                            &cfg,
                            local_status::LocalRequest::DbCheck { full, telemetry },
                        )
                        .await?
                        {
                            let ok = res["ok"].as_bool().unwrap_or(false);
                            println!("{}", serde_json::to_string_pretty(&res)?);
                            if !ok {
                                anyhow::bail!("SQLite check reported issues");
                            }
                            return Ok(());
                        }
                    }
                    let (report, ok) =
                        run_db_check(&cfg, full, allow_corrupt_readonly, telemetry).await?;
                    println!("{}", serde_json::to_string_pretty(&report)?);
                    if !ok {
                        anyhow::bail!("SQLite check reported issues");
                    }
                }
                DbCommands::Checkpoint { telemetry } => {
                    if let Some(res) = local_status::request(
                        &cfg,
                        local_status::LocalRequest::DbCheckpoint { telemetry },
                    )
                    .await?
                    {
                        println!("{}", serde_json::to_string_pretty(&res)?);
                        return Ok(());
                    }
                    let target_path = resolve_target_db(telemetry);
                    let (busy, log, checkpointed) = if telemetry {
                        let tdb = monarr_db::TelemetryDb::open_for_maintenance(
                            &target_path,
                            false,
                            false,
                        )?;
                        tdb.checkpoint_truncate().await?
                    } else {
                        let db = monarr_db::Database::open_existing_for_maintenance(&target_path)?;
                        db.checkpoint_truncate().await?
                    };
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&serde_json::json!({
                            "db_path": target_path,
                            "database": if telemetry { "telemetry" } else { "main" },
                            "busy": busy,
                            "log_frames": log,
                            "checkpointed_frames": checkpointed,
                        }))?
                    );
                }
                DbCommands::Backup { output, telemetry } => {
                    let abs_output = std::path::absolute(&output)?;
                    if let Some(res) = local_status::request(
                        &cfg,
                        local_status::LocalRequest::DbBackup {
                            output: abs_output.clone(),
                            telemetry,
                        },
                    )
                    .await?
                    {
                        println!("{}", serde_json::to_string_pretty(&res)?);
                        return Ok(());
                    }
                    let target_path = resolve_target_db(telemetry);
                    if telemetry {
                        let tdb = monarr_db::TelemetryDb::open_for_maintenance(
                            &target_path,
                            false,
                            false,
                        )?;
                        tdb.backup_into(&abs_output).await?;
                    } else {
                        let db = monarr_db::Database::open_existing_for_maintenance(&target_path)?;
                        db.backup_into(&abs_output).await?;
                    }
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&serde_json::json!({
                            "db_path": target_path,
                            "database": if telemetry { "telemetry" } else { "main" },
                            "backup_path": abs_output,
                            "ok": true,
                        }))?
                    );
                }
                DbCommands::Migrate => {
                    let db = monarr_db::Database::open(&main_db_path)?;
                    let rows = db.quick_check().await?;
                    let ok = rows.len() == 1 && rows[0].eq_ignore_ascii_case("ok");
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&serde_json::json!({
                            "db_path": main_db_path,
                            "schema_version": monarr_db::LATEST_SCHEMA_VERSION,
                            "application_id": format!("0x{:08X}", monarr_db::MONARR_DB_APPLICATION_ID),
                            "ok": ok,
                        }))?
                    );
                    if !ok {
                        anyhow::bail!("post-migration SQLite quick_check reported issues");
                    }
                }
                DbCommands::Recover {
                    output,
                    output_flag,
                    force,
                } => {
                    let dest = output
                        .or(output_flag)
                        .unwrap_or_else(|| default_recovered_db_path(&main_db_path));
                    let report = recover_sqlite_database(&main_db_path, &dest, force).await?;
                    println!("{}", serde_json::to_string_pretty(&report)?);
                }
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                DbCommands::Snapshot { .. } | DbCommands::RestoreSnapshot { .. } => {
                    unreachable!("snapshot commands are dispatched before config load")
                }
            }
            Ok(())
        }
        Commands::Transition { action } => {
            let cfg = MonarrConfig::load_or_default(&cli.config)?;
            let rt = MonarrRuntime::build(cfg).await?;
            let out: Result<serde_json::Value> = async {
                let val = match action {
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
                Ok(val)
            }
            .await;
            let _ = rt.shutdown(Duration::from_secs(5)).await;
            println!("{}", serde_json::to_string_pretty(&out?)?);
            Ok(())
        }
        Commands::Feeds { action } => {
            let cfg = MonarrConfig::load_or_default(&cli.config)?;
            let rt = MonarrRuntime::build(cfg).await?;
            let out: Result<serde_json::Value> = async {
                let val = match action {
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
                Ok(val)
            }
            .await;
            let _ = rt.shutdown(Duration::from_secs(5)).await;
            println!("{}", serde_json::to_string_pretty(&out?)?);
            Ok(())
        }
        Commands::Collections { action } => {
            let cfg = MonarrConfig::load_or_default(&cli.config)?;
            let rt = MonarrRuntime::build(cfg).await?;
            let out: Result<serde_json::Value> = async {
                let val = match action {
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
                CollectionsCommands::OverlaysReset { item_id, apply } => {
                    if !apply {
                        serde_json::json!({
                            "ok": true,
                            "dry_run": true,
                            "item_id": item_id,
                            "message": "Preview only: pass --apply to restore original posters and reset Kometa overlay state"
                        })
                    } else {
                        rt.kometa_overlay_reset(item_id.as_deref()).await?
                    }
                }
                };
                Ok(val)
            }
            .await;
            let _ = rt.shutdown(Duration::from_secs(5)).await;
            println!("{}", serde_json::to_string_pretty(&out?)?);
            Ok(())
        }
        Commands::Policy { action } => {
            let cfg = MonarrConfig::load_or_default(&cli.config)?;
            let rt = MonarrRuntime::build(cfg).await?;
            let out: Result<serde_json::Value> = async {
                match action {
                    PolicyCommands::ImportYaml { file, apply } => {
                        let yaml = tokio::fs::read_to_string(&file).await?;
                        rt.import_recyclarr_yaml(&yaml, !apply).await
                    }
                }
                .map_err(Into::into)
            }
            .await;
            let _ = rt.shutdown(Duration::from_secs(5)).await;
            println!("{}", serde_json::to_string_pretty(&out?)?);
            Ok(())
        }
        Commands::CrossSeed { action } => {
            let cfg = MonarrConfig::load_or_default(&cli.config)?;
            let rt = MonarrRuntime::build(cfg).await?;
            let out: Result<serde_json::Value> = async {
                match action {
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
                        .await
                    }
                }
                .map_err(Into::into)
            }
            .await;
            let _ = rt.shutdown(Duration::from_secs(5)).await;
            println!("{}", serde_json::to_string_pretty(&out?)?);
            Ok(())
        }
        Commands::Guardian { action } => {
            let cfg = MonarrConfig::load_or_default(&cli.config)?;
            if matches!(action, GuardianCommands::Audit) {
                if let Some(result) =
                    local_status::query(&cfg, local_status::Query::GuardianAudit).await?
                {
                    println!("{}", serde_json::to_string_pretty(&result)?);
                    return Ok(());
                }
            }
            let rt = MonarrRuntime::build(cfg).await?;
            let out = match action {
                GuardianCommands::Audit => rt.guardian_audit().await,
            };
            let _ = rt.shutdown(Duration::from_secs(5)).await;
            println!("{}", serde_json::to_string_pretty(&out?)?);
            Ok(())
        }
        Commands::QbitHook {
            instance,
            event,
            torrent_id,
            category,
            secret_file,
            url,
        } => {
            #[cfg(feature = "bt-external")]
            {
                let out = run_qbit_hook_cli(
                    &cli.config,
                    &instance,
                    &event,
                    &torrent_id,
                    category,
                    secret_file,
                    &url,
                )
                .await?;
                println!("{}", serde_json::to_string_pretty(&out)?);
                Ok(())
            }
            #[cfg(not(feature = "bt-external"))]
            {
                let _ = (instance, event, torrent_id, category, secret_file, url);
                anyhow::bail!("'bt-external' Cargo feature is not compiled in this binary");
            }
        }
        Commands::Qbit { action } => {
            #[cfg(feature = "bt-external")]
            {
                let out = run_qbit_cli(&cli.config, action).await?;
                println!("{}", serde_json::to_string_pretty(&out)?);
                Ok(())
            }
            #[cfg(not(feature = "bt-external"))]
            {
                let _ = action;
                anyhow::bail!("'bt-external' Cargo feature is not compiled in this binary");
            }
        }
        #[cfg(all(feature = "bt-external", feature = "media-tv"))]
        Commands::TvCheck {
            instance,
            password_stdin,
            check_sources,
        } => {
            let out = tv_check::run(
                tv_check::CheckMedia::Tv,
                &cli.config,
                &instance,
                password_stdin,
                check_sources,
            )
            .await?;
            println!("{}", serde_json::to_string_pretty(&out)?);
            Ok(())
        }
        #[cfg(all(feature = "bt-external", feature = "media-movies"))]
        Commands::MovieCheck {
            instance,
            password_stdin,
            check_sources,
        } => {
            let out = tv_check::run(
                tv_check::CheckMedia::Movie,
                &cli.config,
                &instance,
                password_stdin,
                check_sources,
            )
            .await?;
            println!("{}", serde_json::to_string_pretty(&out)?);
            Ok(())
        }
        #[cfg(feature = "bt-external")]
        Commands::TransferCheck => {
            unreachable!("transfer-check is dispatched before bootstrap")
        }
        #[cfg(feature = "media-music")]
        Commands::MusicPreview { .. } => {
            unreachable!("music-preview is dispatched before bootstrap")
        }
        #[cfg(feature = "mediaserver")]
        Commands::ExternalLibrary { action } => {
            let out = external_library::run(&cli.config, action).await?;
            println!("{}", serde_json::to_string_pretty(&out)?);
            Ok(())
        }
        #[cfg(any(feature = "media-books", feature = "media-illustrated"))]
        Commands::ReaderDelivery(args) => {
            let out = reader_delivery::run(&cli.config, args).await?;
            println!("{}", serde_json::to_string_pretty(&out)?);
            Ok(())
        }
        #[cfg(feature = "swarm")]
        Commands::Mycelium(args) => {
            let cfg = MonarrConfig::load_or_default(&cli.config)?;
            swarm_cli::run_mycelium_cli(cfg, args).await
        }
    }
}

async fn run_db_check(
    cfg: &MonarrConfig,
    full: bool,
    allow_corrupt_readonly: bool,
    telemetry: bool,
) -> Result<(serde_json::Value, bool)> {
    let db_path = cfg.resolved_db_path();
    let target_path = if telemetry {
        let sibling = monarr_db::TelemetryDb::sibling_path(&db_path);
        let explicit_telemetry_path = db_path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.to_ascii_lowercase().starts_with("telemetry.db"))
            || (cfg.general.db_path.is_some() && !sibling.exists() && db_path.exists());
        if explicit_telemetry_path {
            db_path
        } else {
            sibling
        }
    } else {
        db_path
    };
    let rows = if telemetry {
        monarr_db::TelemetryDb::check_readonly(&target_path, full, allow_corrupt_readonly)?
    } else {
        let db = if allow_corrupt_readonly {
            monarr_db::Database::open_readonly_for_recovery(&target_path)?
        } else {
            monarr_db::Database::open_readonly(&target_path)?
        };
        if full {
            db.integrity_check().await?
        } else {
            db.quick_check().await?
        }
    };
    let ok = rows.len() == 1 && rows[0].eq_ignore_ascii_case("ok");
    Ok((
        serde_json::json!({
            "db_path": target_path,
            "database": if telemetry { "telemetry" } else { "main" },
            "database_kind": if telemetry { "telemetry" } else { "monarr" },
            "mode": if full { "integrity_check" } else { "quick_check" },
            "read_only": true,
            "read_only_recovery": allow_corrupt_readonly,
            "ok": ok,
            "results": rows,
        }),
        ok,
    ))
}

fn secrets_action_uses_local_runtime(action: &SecretsCommands) -> bool {
    match action {
        SecretsCommands::List
        | SecretsCommands::Delete { .. }
        | SecretsCommands::RotateKey { .. } => true,
        SecretsCommands::Set { verify, .. } => !*verify,
        SecretsCommands::ImportBtnFromProwlarr {
            from_file, verify, ..
        } => from_file.is_some() && !*verify,
        SecretsCommands::ExtractPasskey { from_transfers, .. } => !*from_transfers,
    }
}

async fn rotate_vault_master_key_offline(
    cfg: &MonarrConfig,
    backup_override: Option<&std::path::Path>,
) -> Result<serde_json::Value> {
    if std::env::var("MONARR_VAULT_KEY")
        .ok()
        .is_some_and(|v| !v.trim().is_empty())
    {
        anyhow::bail!(
            "refusing `monarr secrets rotate-key` while MONARR_VAULT_KEY environment override is set; unset MONARR_VAULT_KEY to rotate file-backed vault key"
        );
    }
    if local_status::query(cfg, local_status::Query::Status)
        .await?
        .is_some()
    {
        anyhow::bail!(
            "refusing vault key rotation while a live monarr daemon is running; stop monarr before rotating .vault.key"
        );
    }

    let key_path = match std::env::var("MONARR_VAULT_KEY_FILE")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    {
        Some(p) => PathBuf::from(p),
        None => monarr_core::SecretVault::key_path_for(&cfg.general.data_dir),
    };
    let backup_path = match backup_override {
        Some(p) => p.to_path_buf(),
        None => {
            let mut os = key_path.as_os_str().to_os_string();
            os.push(".bak");
            PathBuf::from(os)
        }
    };

    let db_path = cfg.resolved_db_path();
    let db = monarr_db::Database::open_existing_for_maintenance(&db_path)?;
    let (old_vault, new_vault, staged_new_key_path) =
        monarr_core::SecretVault::backup_and_stage_rotated_key(&key_path, &backup_path)?;

    let report = match db.rotate_all_vault_records(&old_vault, &new_vault).await {
        Ok(rep) => rep,
        Err(err) => {
            let _ = std::fs::remove_file(&staged_new_key_path);
            return Err(err.into());
        }
    };

    monarr_core::SecretVault::commit_staged_key(&staged_new_key_path, &key_path)?;

    Ok(serde_json::json!({
        "ok": true,
        "db_path": db_path,
        "key_path": key_path,
        "backup_path": backup_path,
        "rotated_secrets": report.rotated_secrets,
        "rotated_livetv_streams": report.rotated_livetv_streams,
        "rotated_kv_blobs": report.rotated_kv_blobs,
        "migrated_artwork_hmac": report.migrated_artwork_hmac,
    }))
}

fn build_extract_passkey_payload(
    source_field: &str,
    source_value: serde_json::Value,
    key: Option<String>,
    label: Option<String>,
    overwrite: bool,
) -> serde_json::Value {
    let mut obj = serde_json::Map::new();
    obj.insert(source_field.to_string(), source_value);
    obj.insert("key".to_string(), serde_json::json!(key));
    obj.insert("label".to_string(), serde_json::json!(label));
    obj.insert("overwrite".to_string(), serde_json::Value::Bool(overwrite));
    serde_json::Value::Object(obj)
}

fn default_recovered_db_path(db_path: &std::path::Path) -> PathBuf {
    let mut os = db_path.as_os_str().to_os_string();
    os.push(".recovered.db");
    PathBuf::from(os)
}

fn sqlite_quote_ident(ident: &str) -> String {
    format!("\"{}\"", ident.replace('"', "\"\""))
}

async fn recover_sqlite_database(
    source: &std::path::Path,
    dest: &std::path::Path,
    force: bool,
) -> Result<serde_json::Value> {
    use monarr_db::rusqlite::{Connection, OpenFlags};

    let src_meta = std::fs::metadata(source)
        .map_err(|e| anyhow::anyhow!("cannot read source database '{}': {e}", source.display()))?;
    if !src_meta.is_file() {
        anyhow::bail!(
            "source database '{}' is not a regular file",
            source.display()
        );
    }
    let src_canon = std::fs::canonicalize(source)?;

    match std::fs::symlink_metadata(dest) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                anyhow::bail!("refusing symlink recovery destination '{}'", dest.display());
            }
            if meta.is_dir() {
                anyhow::bail!("recovery destination '{}' is a directory", dest.display());
            }
            if std::fs::canonicalize(dest).is_ok_and(|dest_canon| dest_canon == src_canon) {
                anyhow::bail!(
                    "refusing to overwrite source database '{}' in place; specify a separate output path",
                    source.display()
                );
            }
            if !force {
                anyhow::bail!(
                    "recovery destination '{}' already exists (pass --force to overwrite)",
                    dest.display()
                );
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }

    if dest.file_name().is_none() {
        anyhow::bail!(
            "recovery destination '{}' must include a file name",
            dest.display()
        );
    }
    let parent = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    std::fs::create_dir_all(parent)?;
    if std::fs::canonicalize(parent)
        .ok()
        .zip(dest.file_name())
        .is_some_and(|(parent_canon, fname)| parent_canon.join(fname) == src_canon)
    {
        anyhow::bail!(
            "refusing to overwrite source database '{}' in place; specify a separate output path",
            source.display()
        );
    }

    /// Returns a `-wal` or `-journal` sidecar that may still hold pages for `db`. A plain rename of
    /// the main file would drop those pages, or let SQLite replay them onto a different file.
    fn nonempty_sqlite_sidecar(db: &std::path::Path) -> Option<PathBuf> {
        ["-wal", "-journal"].into_iter().find_map(|suffix| {
            let mut side = db.as_os_str().to_os_string();
            side.push(suffix);
            let side = PathBuf::from(side);
            match std::fs::symlink_metadata(&side) {
                Ok(meta) if meta.is_file() && meta.len() == 0 => None,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                _ => Some(side),
            }
        })
    }

    /// Read-only integrity and foreign key verification of the staged copy before publication.
    fn verify_staged_recovery(path: &std::path::Path) -> Result<Vec<String>> {
        use monarr_db::rusqlite::{Connection, OpenFlags};

        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        let mut integrity = Vec::new();
        {
            let mut stmt = conn.prepare("PRAGMA integrity_check;")?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                integrity.push(row.get::<_, String>(0)?);
            }
        }
        if !(integrity.len() == 1 && integrity[0].eq_ignore_ascii_case("ok")) {
            anyhow::bail!("integrity_check reported {integrity:?}");
        }
        let mut violations: u64 = 0;
        let mut examples = Vec::new();
        {
            let mut stmt = conn.prepare("PRAGMA foreign_key_check;")?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                violations += 1;
                if examples.len() < 8 {
                    let table: String = row.get(0)?;
                    let rowid = row
                        .get::<_, Option<i64>>(1)?
                        .map_or_else(|| "?".to_string(), |v| v.to_string());
                    let parent: String = row.get(2)?;
                    examples.push(format!("{table} rowid {rowid} -> {parent}"));
                }
            }
        }
        if violations > 0 {
            anyhow::bail!(
                "foreign_key_check found {violations} orphaned row(s): {}",
                examples.join(", ")
            );
        }
        drop(conn);
        if let Some(side) = nonempty_sqlite_sidecar(path) {
            anyhow::bail!(
                "staged copy left unpublished SQLite pages in '{}'",
                side.display()
            );
        }
        Ok(integrity)
    }

    if let Some(side) = nonempty_sqlite_sidecar(dest) {
        anyhow::bail!(
            "recovery destination '{}' has a live SQLite sidecar '{}'; stop any process using it and move both aside first",
            dest.display(),
            side.display()
        );
    }

    // Open read-only via monarr-db's recovery mode first to record baseline diagnostics without writing.
    let source_quick_check = {
        let ro_db = monarr_db::Database::open_readonly_for_recovery(source)?;
        ro_db
            .quick_check()
            .await
            .unwrap_or_else(|e| vec![e.to_string()])
    };

    // Stage, verify, and only then atomically publish. Every failure before the final rename leaves
    // an existing destination untouched, and the guard removes all staged artifacts.
    struct StageGuard(PathBuf);
    impl Drop for StageGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let stage_dir = parent.join(format!(".monarr-recover-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir(&stage_dir)?;
    let _stage_guard = StageGuard(stage_dir.clone());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(&stage_dir, std::fs::Permissions::from_mode(0o700));
    }
    let tmp_out = stage_dir.join("recovered.db");

    let src_owned = source.to_path_buf();
    let tmp_owned = tmp_out.clone();
    let (strategy, tables_recovered, rows_recovered, warnings) = tokio::task::spawn_blocking(
        move || -> Result<(&'static str, usize, u64, Vec<String>)> {
            let tmp_out = tmp_owned;
            let tmp_out_str = tmp_out.to_string_lossy().to_string();

            let src_conn = Connection::open_with_flags(
                &src_owned,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )?;
            let _ = src_conn.execute_batch("PRAGMA busy_timeout = 5000;");

            let mut warnings = Vec::new();
            let mut tables_recovered: usize = 0;
            let mut rows_recovered: u64 = 0;

            let strategy: &'static str = match src_conn.execute("VACUUM INTO ?1", [&tmp_out_str]) {
                Ok(_) => {
                    if let Ok(dst_ro) = Connection::open_with_flags(
                        &tmp_out,
                        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
                    ) {
                        if let Ok(mut stmt) = dst_ro.prepare(
                            "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
                        ) {
                            let names: Vec<String> = stmt
                                .query_map([], |r| r.get::<_, String>(0))
                                .ok()
                                .into_iter()
                                .flatten()
                                .flatten()
                                .collect();
                            tables_recovered = names.len();
                            for t in names {
                                let sql = format!("SELECT COUNT(*) FROM {}", sqlite_quote_ident(&t));
                                if let Ok(cnt) = dst_ro.query_row(&sql, [], |r| r.get::<_, i64>(0)) {
                                    rows_recovered = rows_recovered.saturating_add(cnt.max(0) as u64);
                                }
                            }
                        }
                    }
                    "vacuum_into"
                }
                Err(vac_err) => {
                    warnings.push(format!(
                        "VACUUM INTO failed ({vac_err}); falling back to read-only table salvage"
                    ));
                    let _ = std::fs::remove_file(&tmp_out);

                    let mut dst = Connection::open(&tmp_out)?;
                    dst.execute_batch(
                        "PRAGMA foreign_keys = OFF; PRAGMA journal_mode = DELETE; PRAGMA synchronous = FULL;",
                    )?;

                    let schema_rows: Vec<(String, String, String)> = {
                        let mut stmt = src_conn.prepare(
                            "SELECT type, name, sql FROM sqlite_master \
                             WHERE sql IS NOT NULL AND name NOT LIKE 'sqlite_%' \
                             ORDER BY CASE type WHEN 'table' THEN 0 WHEN 'index' THEN 1 WHEN 'trigger' THEN 2 WHEN 'view' THEN 3 ELSE 4 END, rowid",
                        )?;
                        let iter = stmt.query_map([], |r| {
                            Ok((
                                r.get::<_, String>(0)?,
                                r.get::<_, String>(1)?,
                                r.get::<_, String>(2)?,
                            ))
                        })?;
                        let mut out = Vec::new();
                        for item in iter {
                            match item {
                                Ok(v) => out.push(v),
                                Err(e) => warnings.push(format!("sqlite_master scan error: {e}")),
                            }
                        }
                        out
                    };

                    let mut table_names = Vec::new();
                    let mut deferred_ddl = Vec::new();
                    for (kind, name, sql) in schema_rows {
                        if kind == "table" {
                            match dst.execute_batch(&sql) {
                                Ok(()) => table_names.push(name),
                                Err(e) => warnings.push(format!("create table '{name}' failed: {e}")),
                            }
                        } else {
                            deferred_ddl.push((kind, name, sql));
                        }
                    }

                    for tbl in &table_names {
                        let qtbl = sqlite_quote_ident(tbl);
                        let pragma_sql = format!("PRAGMA table_info({qtbl})");
                        let cols: Vec<String> = match dst.prepare(&pragma_sql) {
                            Ok(mut stmt) => stmt
                                .query_map([], |r| r.get::<_, String>(1))
                                .ok()
                                .into_iter()
                                .flatten()
                                .flatten()
                                .collect(),
                            Err(e) => {
                                warnings.push(format!("table_info for '{tbl}' failed: {e}"));
                                continue;
                            }
                        };
                        if cols.is_empty() {
                            continue;
                        }
                        let col_list = cols
                            .iter()
                            .map(|c| sqlite_quote_ident(c))
                            .collect::<Vec<_>>()
                            .join(", ");
                        let placeholders = (1..=cols.len())
                            .map(|i| format!("?{i}"))
                            .collect::<Vec<_>>()
                            .join(", ");
                        let select_sql = format!("SELECT {col_list} FROM {qtbl}");
                        let insert_sql =
                            format!("INSERT OR IGNORE INTO {qtbl} ({col_list}) VALUES ({placeholders})");

                        let mut sel = match src_conn.prepare(&select_sql) {
                            Ok(s) => s,
                            Err(e) => {
                                warnings.push(format!("select prepare for '{tbl}' failed: {e}"));
                                continue;
                            }
                        };
                        let mut rows = match sel.query([]) {
                            Ok(r) => r,
                            Err(e) => {
                                warnings.push(format!("select query for '{tbl}' failed: {e}"));
                                continue;
                            }
                        };

                        let tx = dst.transaction()?;
                        let mut copied_this_table: u64 = 0;
                        {
                            let mut ins = tx.prepare(&insert_sql)?;
                            loop {
                                match rows.next() {
                                    Ok(Some(row)) => {
                                        let mut vals = Vec::with_capacity(cols.len());
                                        let mut row_ok = true;
                                        for idx in 0..cols.len() {
                                            match row.get::<_, monarr_db::rusqlite::types::Value>(idx)
                                            {
                                                Ok(v) => vals.push(v),
                                                Err(e) => {
                                                    warnings.push(format!(
                                                        "row read error in '{tbl}': {e}"
                                                    ));
                                                    row_ok = false;
                                                    break;
                                                }
                                            }
                                        }
                                        if row_ok {
                                            if let Err(e) = ins.execute(
                                                monarr_db::rusqlite::params_from_iter(vals),
                                            ) {
                                                warnings.push(format!(
                                                    "row insert error in '{tbl}': {e}"
                                                ));
                                            } else {
                                                copied_this_table += 1;
                                            }
                                        }
                                    }
                                    Ok(None) => break,
                                    Err(e) => {
                                        warnings.push(format!(
                                            "stopped scanning '{tbl}' after {copied_this_table} row(s): {e}"
                                        ));
                                        break;
                                    }
                                }
                            }
                        }
                        tx.commit()?;
                        tables_recovered += 1;
                        rows_recovered = rows_recovered.saturating_add(copied_this_table);
                    }

                    for (kind, name, sql) in deferred_ddl {
                        if let Err(e) = dst.execute_batch(&sql) {
                            warnings.push(format!("recreate {kind} '{name}' failed: {e}"));
                        }
                    }
                    let _ = dst.execute_batch("PRAGMA optimize;");
                    drop(dst);
                    "table_salvage"
                }
            };

            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                std::fs::set_permissions(&tmp_out, std::fs::Permissions::from_mode(0o600))?;
            }
            Ok((strategy, tables_recovered, rows_recovered, warnings))
        },
    )
    .await??;

    let probe_path = stage_dir.join("open-probe.db");
    let (staged, probe, dest_label) = (
        tmp_out.clone(),
        probe_path.clone(),
        dest.display().to_string(),
    );
    let recovered_integrity_check = tokio::task::spawn_blocking(move || -> Result<Vec<String>> {
        let integrity = verify_staged_recovery(&staged).map_err(|e| {
            anyhow::anyhow!(
                "recovered database failed verification before publication ({e}); destination '{dest_label}' left unchanged"
            )
        })?;
        std::fs::copy(&staged, &probe)?;
        Ok(integrity)
    })
    .await??;

    // Exercise Monarr's normal open path (startup quick_check, WAL and migrations) on a disposable
    // copy so open side effects and migration failures never reach the artifact being published.
    let recovered_quick_check = {
        let probe_db = monarr_db::Database::open(&probe_path).map_err(|e| {
            anyhow::anyhow!(
                "recovered database failed Monarr open verification ({e}); destination '{}' left unchanged",
                dest.display()
            )
        })?;
        let checked = probe_db.quick_check().await;
        drop(probe_db);
        checked?
    };
    let verified_ok =
        recovered_quick_check.len() == 1 && recovered_quick_check[0].eq_ignore_ascii_case("ok");
    if !verified_ok {
        anyhow::bail!(
            "recovered database failed verification quick_check: {:?}; destination '{}' left unchanged",
            recovered_quick_check,
            dest.display()
        );
    }

    let final_dest = dest.to_path_buf();
    tokio::task::spawn_blocking(move || -> Result<()> {
        // Durably publish the verified bytes, then persist the directory entry.
        std::fs::File::open(&tmp_out)?.sync_all()?;
        std::fs::rename(&tmp_out, &final_dest)?;
        #[cfg(unix)]
        {
            let dir = final_dest
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| std::path::Path::new("."));
            if let Ok(dir) = std::fs::File::open(dir) {
                if let Err(err) = dir.sync_all() {
                    if err.kind() != std::io::ErrorKind::InvalidInput {
                        return Err(err.into());
                    }
                }
            }
        }
        Ok(())
    })
    .await??;

    Ok(serde_json::json!({
        "ok": true,
        "source_db": source,
        "recovered_db": dest,
        "strategy": strategy,
        "source_quick_check": source_quick_check,
        "recovered_integrity_check": recovered_integrity_check,
        "recovered_quick_check": recovered_quick_check,
        "tables_recovered": tables_recovered,
        "rows_recovered": rows_recovered,
        "warnings": warnings,
        "next_steps": format!(
            "Stop Monarr, archive the damaged database, move '{}' into '{}', and restart Monarr.",
            dest.display(),
            source.display()
        ),
    }))
}

fn read_secret_input(key: &str, from_stdin: bool) -> Result<monarr_core::Zeroizing<String>> {
    use std::io::{IsTerminal as _, Read as _, Write as _};

    if from_stdin {
        let mut buf = monarr_core::Zeroizing::new(String::new());
        std::io::stdin().read_to_string(&mut buf)?;
        let trimmed = monarr_core::Zeroizing::new(buf.trim().to_string());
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

    let _guard = crate::terminal::EchoGuard::hide().map_err(|_| {
        anyhow::anyhow!("hidden TTY echo is unavailable; pass `--from-stdin` instead")
    })?;
    eprint!("Enter secret value for '{key}' (input hidden): ");
    let _ = std::io::stderr().flush();

    let mut line = monarr_core::Zeroizing::new(String::new());
    std::io::stdin().read_line(&mut line)?;
    let trimmed = monarr_core::Zeroizing::new(line.trim().to_string());
    if trimmed.is_empty() {
        anyhow::bail!("empty secret value entered for '{key}'");
    }
    Ok(trimmed)
}

const MAX_DETACHED_PROWLARR_EXPORT_BYTES: usize = 16 * 1024 * 1024;

fn retired_prowlarr_btn_import_error() -> anyhow::Error {
    anyhow::anyhow!(
        "live Prowlarr HTTP scraping in 'monarr secrets import-btn-from-prowlarr' is retired; pass a detached export via '--from-file <export.json>', set the key directly with 'monarr secrets set btn.api_key --from-stdin', or run offline 'monarr import-arr --kind prowlarr --snapshot <export.json>'"
    )
}

#[cfg(unix)]
const fn prowlarr_export_unix_open_flags() -> i32 {
    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))]
    {
        // O_NONBLOCK | O_NOFOLLOW
        0x0004 | 0x0100
    }
    #[cfg(all(
        target_os = "linux",
        any(
            target_arch = "aarch64",
            target_arch = "arm",
            target_arch = "powerpc",
            target_arch = "powerpc64"
        )
    ))]
    {
        // O_NONBLOCK | O_NOFOLLOW
        0o4000 | 0o100000
    }
    #[cfg(all(
        target_os = "linux",
        not(any(
            target_arch = "aarch64",
            target_arch = "arm",
            target_arch = "powerpc",
            target_arch = "powerpc64"
        ))
    ))]
    {
        // O_NONBLOCK | O_NOFOLLOW
        0o4000 | 0o400000
    }
    #[cfg(not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly",
        target_os = "linux"
    )))]
    {
        0
    }
}

fn metadata_matches_regular_export(a: &std::fs::Metadata, b: &std::fs::Metadata) -> bool {
    if a.len() != b.len() || a.modified().ok() != b.modified().ok() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if a.dev() != b.dev() || a.ino() != b.ino() {
            return false;
        }
    }
    true
}

fn read_detached_prowlarr_export_bytes(
    path: &std::path::Path,
) -> Result<monarr_core::Zeroizing<Vec<u8>>> {
    use std::io::Read as _;

    let raw = path.to_string_lossy();
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        anyhow::bail!("detached Prowlarr export path must not be empty");
    }
    let lowered = trimmed.to_ascii_lowercase();
    if lowered.starts_with("http://") || lowered.starts_with("https://") || trimmed.contains("://")
    {
        anyhow::bail!("detached Prowlarr export must be a local file path, not a URL");
    }

    let meta_before = std::fs::symlink_metadata(path)
        .map_err(|_| anyhow::anyhow!("detached Prowlarr export file is unavailable"))?;
    if meta_before.file_type().is_symlink() {
        anyhow::bail!("detached Prowlarr export symlink rejected");
    }
    if !meta_before.file_type().is_file() {
        anyhow::bail!("detached Prowlarr export must be a regular file");
    }
    if meta_before.len() > MAX_DETACHED_PROWLARR_EXPORT_BYTES as u64 {
        anyhow::bail!("detached Prowlarr export exceeds 16 MiB limit");
    }

    let mut open_opts = std::fs::OpenOptions::new();
    open_opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        open_opts.custom_flags(prowlarr_export_unix_open_flags());
    }
    let file = open_opts
        .open(path)
        .map_err(|_| anyhow::anyhow!("detached Prowlarr export file is unavailable"))?;
    let meta_opened = file
        .metadata()
        .map_err(|_| anyhow::anyhow!("detached Prowlarr export file is unavailable"))?;
    if !meta_opened.file_type().is_file()
        || !metadata_matches_regular_export(&meta_before, &meta_opened)
    {
        anyhow::bail!("detached Prowlarr export changed before read");
    }

    let mut buf = monarr_core::Zeroizing::new(Vec::with_capacity(
        (meta_before.len() as usize).min(MAX_DETACHED_PROWLARR_EXPORT_BYTES),
    ));
    (&file)
        .take((MAX_DETACHED_PROWLARR_EXPORT_BYTES as u64) + 1)
        .read_to_end(&mut buf)
        .map_err(|_| anyhow::anyhow!("detached Prowlarr export read failed"))?;
    if buf.len() > MAX_DETACHED_PROWLARR_EXPORT_BYTES {
        anyhow::bail!("detached Prowlarr export exceeds 16 MiB limit");
    }

    let meta_after = file
        .metadata()
        .map_err(|_| anyhow::anyhow!("detached Prowlarr export changed during read"))?;
    let path_after = std::fs::symlink_metadata(path)
        .map_err(|_| anyhow::anyhow!("detached Prowlarr export changed during read"))?;
    if path_after.file_type().is_symlink()
        || !meta_after.file_type().is_file()
        || meta_after.len() != buf.len() as u64
        || !metadata_matches_regular_export(&meta_before, &meta_after)
        || !metadata_matches_regular_export(&meta_before, &path_after)
    {
        anyhow::bail!("detached Prowlarr export changed during read");
    }

    Ok(buf)
}

async fn import_btn_from_prowlarr(
    rt: &MonarrRuntime,
    from_file: Option<&std::path::Path>,
    dry_run: bool,
    verify: bool,
) -> Result<serde_json::Value> {
    // Reject legacy [arr_sync] Prowlarr live scraping before any vault/config lookup or HTTP client creation.
    let Some(export_path) = from_file else {
        return Err(retired_prowlarr_btn_import_error());
    };

    let path_owned = export_path.to_path_buf();
    let buf = tokio::task::spawn_blocking(move || read_detached_prowlarr_export_bytes(&path_owned))
        .await
        .map_err(|_| anyhow::anyhow!("detached Prowlarr export reader task failed"))??;
    let items: Vec<serde_json::Value> = serde_json::from_slice(&buf)
        .map_err(|_| anyhow::anyhow!("detached Prowlarr export must be a valid JSON array"))?;
    let mut matched: Option<(String, monarr_core::Zeroizing<String>)> = None;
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
                            .map(|s| monarr_core::Zeroizing::new(s.to_owned()))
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
        anyhow::bail!(
            "BroadcastheNet indexer or non-empty apiKey field was not found in detached Prowlarr export"
        );
    };
    if is_masked_secret_placeholder(raw_key.as_str()) {
        anyhow::bail!(
            "detached Prowlarr export ({prowlarr_name}) contains a masked placeholder instead of the raw BTN key (`privacy: apiKey` redaction); enter `btn.api_key` directly via `monarr secrets set btn.api_key --from-stdin`"
        );
    }
    let hint = monarr_core::mask_secret_hint(raw_key.as_str());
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
                "value": raw_key.as_str(),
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

// Register Unix signals synchronously so a stop during startup is queued
// even while the caller is still opening databases and starting listeners.
fn shutdown_signal() -> std::io::Result<impl std::future::Future<Output = ()>> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut terminate = signal(SignalKind::terminate())?;
        let mut interrupt = signal(SignalKind::interrupt())?;
        Ok(async move {
            tokio::select! {
                _ = terminate.recv() => {},
                _ = interrupt.recv() => {},
            }
        })
    }

    #[cfg(not(unix))]
    Ok(async {
        let _ = tokio::signal::ctrl_c().await;
    })
}

#[cfg(feature = "bt-external")]
struct ResolvedCliQbit {
    canonical_id: String,
    qbit_cfg: monarr_core::config::QbittorrentConfig,
    profile_dir: PathBuf,
    binary_path: PathBuf,
    hook_secret_path: PathBuf,
}

#[cfg(feature = "bt-external")]
fn resolve_cli_qbit(
    config_path: &std::path::Path,
    instance: &str,
    profile_override: Option<PathBuf>,
    binary_override: Option<PathBuf>,
    secret_override: Option<PathBuf>,
) -> Result<ResolvedCliQbit> {
    let inst = instance.trim();
    if inst.is_empty() {
        anyhow::bail!("--instance cannot be empty");
    }
    let mut cfg = MonarrConfig::load_or_default(config_path)?;
    cfg.rebase_default_data_paths();
    let qbit_cfg = cfg
        .clients
        .all_qbittorrent_configs()
        .into_iter()
        .find(|q| q.effective_instance_id().eq_ignore_ascii_case(inst))
        .unwrap_or_else(|| monarr_core::config::QbittorrentConfig {
            id: Some(inst.to_string()),
            url: "http://127.0.0.1:8080".to_string(),
            username: "admin".to_string(),
            mode: monarr_core::QbittorrentMode::Managed,
            ..Default::default()
        });
    let canonical_id = qbit_cfg.effective_instance_id();
    let profile_dir = match profile_override {
        Some(p) => p,
        None => MonarrRuntime::resolve_qbit_profile_dir(&cfg, &qbit_cfg)?,
    };
    let binary_path = match binary_override {
        Some(b) => b,
        None => MonarrRuntime::resolve_qbit_binary_path(&cfg, &qbit_cfg)?,
    };
    let hook_secret_path = match secret_override {
        Some(s) => s,
        None => MonarrRuntime::resolve_qbit_hook_secret_path(&cfg, &qbit_cfg)?,
    };
    Ok(ResolvedCliQbit {
        canonical_id,
        qbit_cfg,
        profile_dir,
        binary_path,
        hook_secret_path,
    })
}

#[cfg(feature = "bt-external")]
async fn run_qbit_hook_cli(
    config_path: &std::path::Path,
    instance: &str,
    event: &str,
    torrent_id: &str,
    category: Option<String>,
    secret_file: Option<PathBuf>,
    base_url: &str,
) -> Result<serde_json::Value> {
    let ev = event.trim().to_ascii_lowercase();
    if !matches!(ev.as_str(), "finished" | "added") {
        anyhow::bail!("invalid --event '{event}'; expected 'finished' or 'added'");
    }
    let tid = torrent_id.trim();
    if tid.is_empty() || tid.chars().any(char::is_control) {
        anyhow::bail!("--id (torrent_id) cannot be empty or contain control characters");
    }
    let parsed_base = url::Url::parse(base_url.trim())?;
    if !matches!(parsed_base.scheme(), "http" | "https") {
        anyhow::bail!("unsupported --url scheme '{}'", parsed_base.scheme());
    }

    let (canonical_id, resolved_secret_path) = if let Some(sf) = secret_file {
        let inst = instance.trim();
        if inst.is_empty() {
            anyhow::bail!("--instance cannot be empty");
        }
        (inst.to_string(), sf)
    } else {
        // NOTE: Do NOT open monarr.db here because locking_mode=EXCLUSIVE would contend with `monarr serve`.
        let r = resolve_cli_qbit(config_path, instance, None, None, None)?;
        (r.canonical_id, r.hook_secret_path)
    };

    let secret = monarr_clients::qbit_hook::read_hook_secret_file(&resolved_secret_path)?;
    let payload = monarr_clients::qbit_hook::QbitHookPayload {
        instance_id: canonical_id.clone(),
        event: ev,
        torrent_id: tid.to_string(),
        category: category
            .map(|c| c.trim().to_string())
            .filter(|c| !c.is_empty()),
        emitted_at: Some(chrono::Utc::now()),
        ..Default::default()
    };
    let body = serde_json::to_vec(&payload)?;
    let ts = chrono::Utc::now().timestamp();
    let sig =
        monarr_clients::qbit_hook::sign_hook_payload(secret.expose_secret().as_bytes(), ts, &body);

    let encoded_inst: String =
        url::form_urlencoded::byte_serialize(canonical_id.as_bytes()).collect();
    let endpoint = format!(
        "{}/api/v1/qbit/instances/{encoded_inst}/hook",
        base_url.trim().trim_end_matches('/')
    );
    let validated_endpoint = monarr_kernel::validate_http_url_with_policy(
        &endpoint,
        monarr_kernel::IpScopePolicy::AllowPrivateButBlockMetadata,
    )?;
    let client = monarr_kernel::HttpClientPool::try_shared()?.no_redirect_lan_safe();
    let resp = client
        .post(validated_endpoint)
        .timeout(Duration::from_secs(5))
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .header(
            monarr_clients::qbit_hook::HOOK_HEADER_TIMESTAMP,
            ts.to_string(),
        )
        .header(monarr_clients::qbit_hook::HOOK_HEADER_SIGNATURE, sig)
        .body(body)
        .send()
        .await?;
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        anyhow::bail!("qbit-hook POST {endpoint} failed with HTTP {status}: {text}");
    }
    Ok(serde_json::from_str(&text)
        .unwrap_or_else(|_| serde_json::json!({ "accepted": true, "status": status.as_u16() })))
}

#[cfg(feature = "bt-external")]
async fn run_qbit_cli(
    config_path: &std::path::Path,
    action: QbitCommands,
) -> Result<serde_json::Value> {
    use monarr_clients::{qbit_db_guard, qbit_hook, qbit_provision, qbit_supervisor};

    let parse_host_port = |raw_url: &str| -> (String, u16) {
        if let Ok(u) = url::Url::parse(raw_url.trim()) {
            (
                u.host_str().unwrap_or("127.0.0.1").to_string(),
                u.port_or_known_default().unwrap_or(8080),
            )
        } else {
            ("127.0.0.1".to_string(), 8080)
        }
    };

    match action {
        QbitCommands::InitConfig {
            instance,
            profile_dir,
            webui_address,
            webui_port,
            torrenting_port,
            username,
            save_path,
            hook_enabled,
            hook_secret_file,
            monarr_bin,
            overwrite,
            dry_run,
        } => {
            let r = resolve_cli_qbit(config_path, &instance, profile_dir, None, hook_secret_file)?;
            let (def_addr, def_port) = parse_host_port(&r.qbit_cfg.url);
            let effective_hook = hook_enabled || r.qbit_cfg.hook_enabled;
            let platform = qbit_provision::QbitConfigPlatform::current();
            let preview_cfg = r
                .profile_dir
                .join("qBittorrent")
                .join("config")
                .join(platform.config_filename());
            let vault_key = r
                .qbit_cfg
                .vault_api_key_keys()
                .into_iter()
                .next()
                .unwrap_or_else(|| format!("clients.qbittorrent.{}.api_key", r.canonical_id));
            if dry_run {
                return Ok(serde_json::json!({
                    "ok": true,
                    "dry_run": true,
                    "instance_id": r.canonical_id,
                    "profile_dir": r.profile_dir,
                    "config_path": preview_cfg,
                    "migration_version": qbit_provision::QBIT_MIGRATION_VERSION,
                    "hook_enabled": effective_hook,
                    "hook_secret_path": r.hook_secret_path,
                    "vault_key": vault_key,
                    "overwrite": overwrite,
                }));
            }
            let bin_str = monarr_bin
                .or_else(|| {
                    std::env::current_exe()
                        .ok()
                        .map(|p| p.to_string_lossy().to_string())
                })
                .unwrap_or_else(|| "monarr".to_string());
            let opts = qbit_provision::QbitProvisionOptions {
                instance_id: r.canonical_id.clone(),
                webui_address: webui_address.unwrap_or(def_addr),
                webui_port: webui_port.unwrap_or(def_port),
                torrenting_port,
                username: username.unwrap_or_else(|| {
                    if r.qbit_cfg.username.trim().is_empty() {
                        "admin".to_string()
                    } else {
                        r.qbit_cfg.username.clone()
                    }
                }),
                save_path,
                hook_enabled: effective_hook,
                monarr_binary_path: bin_str,
                platform,
                ..Default::default()
            };
            let (profile, _rendered) =
                qbit_provision::provision_profile_dir(&r.profile_dir, &opts, overwrite)?;
            let hook_secret_written = if !r.hook_secret_path.exists() || overwrite {
                let sec = qbit_hook::generate_hook_secret()?;
                qbit_hook::write_hook_secret_file(&r.hook_secret_path, &sec)?;
                true
            } else {
                false
            };
            // SECURITY: Never print generated API key or hook HMAC secret to stdout.
            Ok(serde_json::json!({
                "ok": true,
                "dry_run": false,
                "instance_id": r.canonical_id,
                "profile": profile,
                "api_key_generated": true,
                "vault_key": vault_key,
                "hook_secret_path": r.hook_secret_path,
                "hook_secret_written": hook_secret_written,
            }))
        }
        QbitCommands::Install {
            instance,
            binary,
            lt_series,
            arch,
            dry_run,
        } => {
            let r = resolve_cli_qbit(config_path, &instance, None, binary, None)?;
            let target_arch = arch.as_deref().unwrap_or(std::env::consts::ARCH);
            let target_lt = lt_series.as_deref().or(r.qbit_cfg.lt_series.as_deref());
            let artifact = qbit_supervisor::lookup_pinned_artifact(target_arch, target_lt)
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "no pinned qBittorrent v5.3.1 binary artifact for arch='{target_arch}', lt_series={target_lt:?}"
                    )
                })?;
            if dry_run {
                return Ok(serde_json::json!({
                    "ok": true,
                    "dry_run": true,
                    "instance_id": r.canonical_id,
                    "binary_path": r.binary_path,
                    "artifact": artifact,
                }));
            }
            let _ = monarr_kernel::validate_http_url_with_policy(
                &artifact.url,
                monarr_kernel::IpScopePolicy::PublicOnly,
            )?;
            let client = monarr_kernel::HttpClientPool::try_shared()?.public_no_redirect();
            let install = qbit_supervisor::download_and_verify_binary(
                client,
                &artifact.url,
                &r.binary_path,
                &artifact.sha256,
                Some(artifact.size_bytes),
            )
            .await?;
            Ok(serde_json::json!({
                "ok": true,
                "dry_run": false,
                "instance_id": r.canonical_id,
                "artifact": artifact,
                "install": install,
            }))
        }
        QbitCommands::Start {
            instance,
            profile_dir,
            binary,
            webui_port,
            torrenting_port,
        } => {
            let r = resolve_cli_qbit(config_path, &instance, profile_dir, binary, None)?;
            let (_, def_port) = parse_host_port(&r.qbit_cfg.url);
            let rec = qbit_supervisor::start_or_adopt_managed(
                &r.binary_path,
                &r.profile_dir,
                webui_port.unwrap_or(def_port),
                torrenting_port,
            )?;
            Ok(serde_json::json!({
                "ok": true,
                "instance_id": r.canonical_id,
                "process": rec,
            }))
        }
        QbitCommands::Stop {
            instance,
            profile_dir,
            apply,
            dry_run,
        } => {
            let r = resolve_cli_qbit(config_path, &instance, profile_dir, None, None)?;
            let tracker = qbit_supervisor::SingleSigtermTracker::new();
            let effective_dry_run = dry_run || !apply;
            if effective_dry_run {
                let st = qbit_supervisor::inspect_managed_status(
                    &r.canonical_id,
                    Some(&r.binary_path),
                    Some(&r.profile_dir),
                    Some(&tracker),
                );
                return Ok(serde_json::json!({
                    "ok": true,
                    "dry_run": true,
                    "instance_id": r.canonical_id,
                    "running": st.running,
                    "pid": st.pid,
                    "single_sigterm_only": true,
                }));
            }
            let outcome = match qbit_supervisor::read_pid_record(&r.profile_dir) {
                Some(rec) => tracker.send_graceful_sigterm(rec.pid, &rec.cmdline_marker)?,
                None => qbit_supervisor::QbitStopOutcome::NotRunning { pid: 0 },
            };
            Ok(serde_json::json!({
                "ok": true,
                "dry_run": false,
                "instance_id": r.canonical_id,
                "stop": outcome,
            }))
        }
        QbitCommands::Status {
            instance,
            profile_dir,
            binary,
            hook_secret_file,
        } => {
            let r = resolve_cli_qbit(
                config_path,
                &instance,
                profile_dir,
                binary,
                hook_secret_file,
            )?;
            let managed = qbit_supervisor::inspect_managed_status(
                &r.canonical_id,
                Some(&r.binary_path),
                Some(&r.profile_dir),
                None,
            );
            let version = if managed.binary_exists {
                qbit_supervisor::probe_binary_version(&r.binary_path).ok()
            } else {
                None
            };
            let db_path = qbit_db_guard::resolve_torrents_db_path(&r.profile_dir);
            let db_health = qbit_db_guard::inspect_torrents_db(&db_path).ok();
            let upgrade_guard = qbit_supervisor::evaluate_upgrade_guard(
                qbit_supervisor::PINNED_QBIT_VERSION,
                &[],
                qbit_supervisor::PINNED_APPROVED_VERSIONS,
                Some(&r.binary_path),
            );
            let hook_secret_ok = qbit_hook::read_hook_secret_file(&r.hook_secret_path).is_ok();
            Ok(serde_json::json!({
                "instance_id": r.canonical_id,
                "mode": r.qbit_cfg.mode,
                "managed": managed,
                "version": version,
                "upgrade_guard": upgrade_guard,
                "db_health": db_health,
                "hook_secret_path": r.hook_secret_path,
                "hook_secret_0600_ok": hook_secret_ok,
            }))
        }
        QbitCommands::CheckUpgrade {
            instance,
            binary,
            target_version,
            trackers,
        } => {
            let r = resolve_cli_qbit(config_path, &instance, None, binary, None)?;
            let decision = qbit_supervisor::evaluate_upgrade_guard(
                &target_version,
                &trackers,
                qbit_supervisor::PINNED_APPROVED_VERSIONS,
                Some(&r.binary_path),
            );
            Ok(serde_json::json!({
                "instance_id": r.canonical_id,
                "pinned_version": qbit_supervisor::PINNED_QBIT_VERSION,
                "upgrade_guard": decision,
            }))
        }
        QbitCommands::Upgrade {
            instance,
            binary,
            target_version,
            lt_series,
            arch,
            trackers,
            apply,
            dry_run,
        } => {
            let r = resolve_cli_qbit(config_path, &instance, None, binary, None)?;
            let effective_dry_run = dry_run || !apply;
            let decision = qbit_supervisor::evaluate_upgrade_guard(
                &target_version,
                &trackers,
                qbit_supervisor::PINNED_APPROVED_VERSIONS,
                Some(&r.binary_path),
            );
            if !decision.allowed {
                if effective_dry_run {
                    return Ok(serde_json::json!({
                        "ok": false,
                        "dry_run": true,
                        "instance_id": r.canonical_id,
                        "upgrade_guard": decision,
                    }));
                }
                anyhow::bail!(
                    "upgrade to '{target_version}' blocked by whitelist guard: {}",
                    decision.blocking_reasons.join("; ")
                );
            }
            let target_arch = arch.as_deref().unwrap_or(std::env::consts::ARCH);
            let target_lt = lt_series.as_deref().or(r.qbit_cfg.lt_series.as_deref());
            let artifact = qbit_supervisor::lookup_pinned_artifact(target_arch, target_lt)
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "no pinned qBittorrent binary artifact for arch='{target_arch}', lt_series={target_lt:?}"
                    )
                })?;
            if effective_dry_run {
                return Ok(serde_json::json!({
                    "ok": true,
                    "dry_run": true,
                    "instance_id": r.canonical_id,
                    "binary_path": r.binary_path,
                    "rollback_path": qbit_supervisor::rollback_path_for(&r.binary_path),
                    "upgrade_guard": decision,
                    "artifact": artifact,
                }));
            }
            let _ = monarr_kernel::validate_http_url_with_policy(
                &artifact.url,
                monarr_kernel::IpScopePolicy::PublicOnly,
            )?;
            let client = monarr_kernel::HttpClientPool::try_shared()?.public_no_redirect();
            let install = qbit_supervisor::download_and_verify_binary(
                client,
                &artifact.url,
                &r.binary_path,
                &artifact.sha256,
                Some(artifact.size_bytes),
            )
            .await?;
            Ok(serde_json::json!({
                "ok": true,
                "dry_run": false,
                "instance_id": r.canonical_id,
                "upgrade_guard": decision,
                "artifact": artifact,
                "install": install,
            }))
        }
        QbitCommands::Rollback {
            instance,
            binary,
            apply,
            dry_run,
        } => {
            let r = resolve_cli_qbit(config_path, &instance, None, binary, None)?;
            let prev = qbit_supervisor::rollback_path_for(&r.binary_path);
            let effective_dry_run = dry_run || !apply;
            if effective_dry_run {
                return Ok(serde_json::json!({
                    "ok": prev.is_file(),
                    "dry_run": true,
                    "instance_id": r.canonical_id,
                    "binary_path": r.binary_path,
                    "rollback_path": prev,
                    "rollback_available": prev.is_file(),
                }));
            }
            let restored = qbit_supervisor::rollback_to_previous_binary(&r.binary_path)?;
            Ok(serde_json::json!({
                "ok": true,
                "dry_run": false,
                "instance_id": r.canonical_id,
                "binary_path": restored,
            }))
        }
        QbitCommands::Backup {
            instance,
            profile_dir,
            output,
        } => {
            let r = resolve_cli_qbit(config_path, &instance, profile_dir, None, None)?;
            let db_path = qbit_db_guard::resolve_torrents_db_path(&r.profile_dir);
            let dest = output.unwrap_or_else(|| {
                let stamp = chrono::Utc::now().format("%Y%m%dT%H%M%SZ");
                r.profile_dir
                    .join("backups")
                    .join(format!("torrents-backup-{stamp}.db"))
            });
            let report = qbit_db_guard::backup_torrents_db(&db_path, &dest)?;
            Ok(serde_json::to_value(report)?)
        }
        QbitCommands::Compact {
            instance,
            profile_dir,
            binary,
            apply,
            dry_run,
        } => {
            let r = resolve_cli_qbit(config_path, &instance, profile_dir, binary, None)?;
            let effective_dry_run = dry_run || !apply;
            let managed = qbit_supervisor::inspect_managed_status(
                &r.canonical_id,
                Some(&r.binary_path),
                Some(&r.profile_dir),
                None,
            );
            let db_path = qbit_db_guard::resolve_torrents_db_path(&r.profile_dir);
            let report = qbit_db_guard::compact_torrents_db_offline(
                &db_path,
                managed.running,
                effective_dry_run,
            )?;
            Ok(serde_json::to_value(report)?)
        }
        QbitCommands::Verify {
            instance,
            profile_dir,
            binary,
            lt_series,
            arch,
            sha256,
            hook_secret_file,
        } => {
            let r = resolve_cli_qbit(
                config_path,
                &instance,
                profile_dir,
                binary,
                hook_secret_file,
            )?;
            let expected_sha = if let Some(s) = sha256 {
                s
            } else {
                let target_arch = arch.as_deref().unwrap_or(std::env::consts::ARCH);
                let target_lt = lt_series.as_deref().or(r.qbit_cfg.lt_series.as_deref());
                qbit_supervisor::lookup_pinned_artifact(target_arch, target_lt)
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "no pinned qBittorrent v5.3.1 manifest entry for arch='{target_arch}', lt_series={target_lt:?}; pass --sha256 explicitly"
                        )
                    })?
                    .sha256
            };
            let verified_sha = if r.binary_path.is_file() {
                Some(qbit_supervisor::verify_file_sha256(
                    &r.binary_path,
                    &expected_sha,
                )?)
            } else {
                None
            };
            let version = if r.binary_path.is_file() {
                qbit_supervisor::probe_binary_version(&r.binary_path).ok()
            } else {
                None
            };
            let db_path = qbit_db_guard::resolve_torrents_db_path(&r.profile_dir);
            let db_health = qbit_db_guard::inspect_torrents_db(&db_path)?;
            let hook_secret_status = if r.hook_secret_path.exists() {
                match qbit_hook::read_hook_secret_file(&r.hook_secret_path) {
                    Ok(_) => serde_json::json!({ "present": true, "ok": true }),
                    Err(e) => {
                        serde_json::json!({ "present": true, "ok": false, "error": e.to_string() })
                    }
                }
            } else {
                serde_json::json!({ "present": false, "ok": true })
            };
            let hook_ok = hook_secret_status["ok"].as_bool().unwrap_or(false);
            Ok(serde_json::json!({
                "ok": verified_sha.is_some() && hook_ok && (!db_health.exists || db_health.schema_version_ok),
                "instance_id": r.canonical_id,
                "binary_path": r.binary_path,
                "binary_exists": r.binary_path.is_file(),
                "expected_sha256": expected_sha,
                "verified_sha256": verified_sha,
                "version": version,
                "db_health": db_health,
                "hook_secret_path": r.hook_secret_path,
                "hook_secret": hook_secret_status,
            }))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        build_extract_passkey_payload, is_masked_secret_placeholder, recover_sqlite_database,
        secrets_action_uses_local_runtime, Cli, Commands, DbCommands, MigrateVideoCommands,
        QbitCommands, SecretsCommands,
    };
    use clap::Parser;
    use std::path::PathBuf;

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

    #[test]
    fn qbit_hook_cli_parses_file_secret_and_rejects_inline_secret_flag() {
        let cli = Cli::try_parse_from([
            "monarr",
            "qbit-hook",
            "--instance",
            "primary",
            "--event",
            "finished",
            "--id",
            "deadbeef",
            "--category",
            "tv-btn",
            "--secret-file",
            "/tmp/hook.secret",
            "--url",
            "http://127.0.0.1:8787",
        ])
        .expect("valid qbit-hook args");
        match cli.command {
            Commands::QbitHook {
                instance,
                event,
                torrent_id,
                category,
                secret_file,
                url,
            } => {
                assert_eq!(instance, "primary");
                assert_eq!(event, "finished");
                assert_eq!(torrent_id, "deadbeef");
                assert_eq!(category.as_deref(), Some("tv-btn"));
                assert_eq!(
                    secret_file.as_deref(),
                    Some(std::path::Path::new("/tmp/hook.secret"))
                );
                assert_eq!(url, "http://127.0.0.1:8787");
            }
            _ => panic!("expected QbitHook command"),
        }

        // Security invariant: inline --secret flag MUST NOT exist.
        assert!(Cli::try_parse_from([
            "monarr",
            "qbit-hook",
            "--instance",
            "primary",
            "--event",
            "finished",
            "--id",
            "deadbeef",
            "--secret",
            "should-never-exist",
        ])
        .is_err());
    }

    #[test]
    fn qbit_cli_parses_all_lifecycle_subcommands() {
        for sub in [
            "init-config",
            "install",
            "start",
            "stop",
            "status",
            "check-upgrade",
            "upgrade",
            "rollback",
            "backup",
            "compact",
            "verify",
        ] {
            let parsed = Cli::try_parse_from(["monarr", "qbit", sub])
                .unwrap_or_else(|e| panic!("failed to parse `monarr qbit {sub}`: {e}"));
            assert!(matches!(
                parsed.command,
                Commands::Qbit {
                    action: QbitCommands::InitConfig { .. }
                        | QbitCommands::Install { .. }
                        | QbitCommands::Start { .. }
                        | QbitCommands::Stop { .. }
                        | QbitCommands::Status { .. }
                        | QbitCommands::CheckUpgrade { .. }
                        | QbitCommands::Upgrade { .. }
                        | QbitCommands::Rollback { .. }
                        | QbitCommands::Backup { .. }
                        | QbitCommands::Compact { .. }
                        | QbitCommands::Verify { .. }
                }
            ));
        }
    }

    #[test]
    fn db_cli_parses_check_allow_corrupt_readonly_and_recover() {
        let chk = Cli::try_parse_from([
            "monarr",
            "db",
            "check",
            "--full",
            "--allow-corrupt-readonly",
        ])
        .expect("parse `monarr db check --full --allow-corrupt-readonly`");
        match chk.command {
            Commands::Db {
                action:
                    DbCommands::Check {
                        full,
                        allow_corrupt_readonly,
                        telemetry,
                    },
            } => {
                assert!(full);
                assert!(allow_corrupt_readonly);
                assert!(!telemetry);
            }
            _ => panic!("expected DbCommands::Check"),
        }

        let chk_tel = Cli::try_parse_from(["monarr", "db", "check", "--telemetry"])
            .expect("parse `monarr db check --telemetry`");
        assert!(matches!(
            chk_tel.command,
            Commands::Db {
                action: DbCommands::Check {
                    full: false,
                    allow_corrupt_readonly: false,
                    telemetry: true,
                }
            }
        ));

        let rec_default =
            Cli::try_parse_from(["monarr", "db", "recover"]).expect("parse `monarr db recover`");
        assert!(matches!(
            rec_default.command,
            Commands::Db {
                action: DbCommands::Recover {
                    output: None,
                    output_flag: None,
                    force: false,
                }
            }
        ));

        let rec_out = Cli::try_parse_from([
            "monarr",
            "db",
            "recover",
            "--output",
            "/tmp/out.db",
            "--force",
        ])
        .expect("parse `monarr db recover --output /tmp/out.db --force`");
        match rec_out.command {
            Commands::Db {
                action:
                    DbCommands::Recover {
                        output,
                        output_flag,
                        force,
                    },
            } => {
                assert!(output.is_none());
                assert_eq!(
                    output_flag.as_deref(),
                    Some(std::path::Path::new("/tmp/out.db"))
                );
                assert!(force);
            }
            _ => panic!("expected DbCommands::Recover"),
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn db_cli_parses_snapshot_and_restore_snapshot_and_rejects_missing_options() {
        let snap = Cli::try_parse_from([
            "monarr",
            "-c",
            "/private/monarr.toml",
            "db",
            "snapshot",
            "--output",
            "/tmp/snap-out",
            "--key-file",
            "/private/vault.key",
        ])
        .expect("parse `monarr -c /private/monarr.toml db snapshot`");
        assert_eq!(snap.config, PathBuf::from("/private/monarr.toml"));
        match snap.command {
            Commands::Db {
                action: DbCommands::Snapshot { output, key_file },
            } => {
                assert_eq!(output, PathBuf::from("/tmp/snap-out"));
                assert_eq!(key_file, PathBuf::from("/private/vault.key"));
            }
            _ => panic!("expected DbCommands::Snapshot"),
        }

        let restore = Cli::try_parse_from([
            "monarr",
            "db",
            "restore-snapshot",
            "--input",
            "/tmp/snap-in",
            "--output",
            "/tmp/snap-restored",
            "--key-file",
            "/private/vault.key",
        ])
        .expect("parse `monarr db restore-snapshot`");
        match restore.command {
            Commands::Db {
                action:
                    DbCommands::RestoreSnapshot {
                        input,
                        output,
                        key_file,
                    },
            } => {
                assert_eq!(input, PathBuf::from("/tmp/snap-in"));
                assert_eq!(output, PathBuf::from("/tmp/snap-restored"));
                assert_eq!(key_file, PathBuf::from("/private/vault.key"));
            }
            _ => panic!("expected DbCommands::RestoreSnapshot"),
        }

        // Missing required options must be rejected by clap.
        assert!(Cli::try_parse_from(["monarr", "db", "snapshot"]).is_err());
        assert!(
            Cli::try_parse_from(["monarr", "db", "snapshot", "--output", "/tmp/snap-out"]).is_err()
        );
        assert!(Cli::try_parse_from([
            "monarr",
            "db",
            "snapshot",
            "--key-file",
            "/private/vault.key"
        ])
        .is_err());
        assert!(Cli::try_parse_from(["monarr", "db", "restore-snapshot"]).is_err());
        assert!(Cli::try_parse_from([
            "monarr",
            "db",
            "restore-snapshot",
            "--input",
            "/tmp/snap-in",
            "--output",
            "/tmp/snap-restored",
        ])
        .is_err());
        assert!(Cli::try_parse_from([
            "monarr",
            "db",
            "restore-snapshot",
            "--input",
            "/tmp/snap-in",
            "--key-file",
            "/private/vault.key",
        ])
        .is_err());
        assert!(Cli::try_parse_from([
            "monarr",
            "db",
            "restore-snapshot",
            "--output",
            "/tmp/snap-restored",
            "--key-file",
            "/private/vault.key",
        ])
        .is_err());
    }

    #[cfg(all(feature = "bt-external", feature = "media-tv"))]
    #[test]
    fn tv_check_cli_parses_and_requires_instance() {
        let parsed = Cli::try_parse_from([
            "monarr",
            "-c",
            "/tmp/profile.toml",
            "tv-check",
            "--instance",
            "tv-qbit",
            "--password-stdin",
        ])
        .expect("tv-check should parse with --instance and --password-stdin");
        assert_eq!(parsed.config, PathBuf::from("/tmp/profile.toml"));
        match parsed.command {
            Commands::TvCheck {
                instance,
                password_stdin,
                check_sources,
            } => {
                assert_eq!(instance, "tv-qbit");
                assert!(password_stdin);
                assert!(!check_sources);
            }
            _ => panic!("expected Commands::TvCheck"),
        }

        let parsed_sources = Cli::try_parse_from([
            "monarr",
            "tv-check",
            "--instance",
            "tv-qbit",
            "--check-sources",
        ])
        .expect("tv-check should parse with --check-sources");
        match parsed_sources.command {
            Commands::TvCheck {
                instance,
                password_stdin,
                check_sources,
            } => {
                assert_eq!(instance, "tv-qbit");
                assert!(!password_stdin);
                assert!(check_sources);
            }
            _ => panic!("expected Commands::TvCheck"),
        }

        assert!(Cli::try_parse_from(["monarr", "tv-check"]).is_err());
        assert!(
            Cli::try_parse_from(["monarr", "tv-check", "--instance", "tv-qbit", "--password"])
                .is_err()
        );
    }

    #[cfg(all(feature = "bt-external", feature = "media-movies"))]
    #[test]
    fn movie_check_cli_parses_and_requires_instance() {
        let parsed = Cli::try_parse_from([
            "monarr",
            "-c",
            "/tmp/profile.toml",
            "movie-check",
            "--instance",
            "movie-qbit",
            "--password-stdin",
        ])
        .expect("movie-check should parse with --instance and --password-stdin");
        assert_eq!(parsed.config, PathBuf::from("/tmp/profile.toml"));
        match parsed.command {
            Commands::MovieCheck {
                instance,
                password_stdin,
                check_sources,
            } => {
                assert_eq!(instance, "movie-qbit");
                assert!(password_stdin);
                assert!(!check_sources);
            }
            _ => panic!("expected Commands::MovieCheck"),
        }

        let parsed_sources = Cli::try_parse_from([
            "monarr",
            "movie-check",
            "--instance",
            "movie-qbit",
            "--check-sources",
        ])
        .expect("movie-check should parse with --check-sources");
        match parsed_sources.command {
            Commands::MovieCheck {
                instance,
                password_stdin,
                check_sources,
            } => {
                assert_eq!(instance, "movie-qbit");
                assert!(!password_stdin);
                assert!(check_sources);
            }
            _ => panic!("expected Commands::MovieCheck"),
        }

        assert!(Cli::try_parse_from(["monarr", "movie-check"]).is_err());
        assert!(Cli::try_parse_from([
            "monarr",
            "movie-check",
            "--instance",
            "movie-qbit",
            "--password"
        ])
        .is_err());
    }

    #[cfg(feature = "media-music")]
    #[test]
    fn music_preview_cli_parses_and_requires_input() {
        let parsed = Cli::try_parse_from([
            "monarr",
            "music-preview",
            "--input",
            "/tmp/lidarr-export.json",
        ])
        .expect("music-preview should parse with --input");
        match parsed.command {
            Commands::MusicPreview { input } => {
                assert_eq!(input, PathBuf::from("/tmp/lidarr-export.json"));
            }
            _ => panic!("expected Commands::MusicPreview"),
        }

        assert!(Cli::try_parse_from(["monarr", "music-preview"]).is_err());
        assert!(Cli::try_parse_from(["monarr", "music-preview", "--apply"]).is_err());
    }

    #[cfg(feature = "mediaserver")]
    #[test]
    fn external_library_cli_parses_and_rejects_token_flags() {
        use crate::external_library;

        let snap = Cli::try_parse_from([
            "monarr",
            "-c",
            "/tmp/private.toml",
            "external-library",
            "snapshot",
            "--provider",
            "jellyfin",
            "--server",
            "srv-1",
            "--library",
            "lib-1",
            "--viewer",
            "usr-1",
        ])
        .expect("external-library snapshot should parse");
        assert_eq!(snap.config, PathBuf::from("/tmp/private.toml"));
        match snap.command {
            Commands::ExternalLibrary {
                action: external_library::ExternalLibraryCommands::Snapshot { scope },
            } => {
                assert_eq!(scope.provider, external_library::ProviderArg::Jellyfin);
                assert_eq!(scope.server, "srv-1");
                assert_eq!(scope.library, "lib-1");
                assert_eq!(scope.viewer, "usr-1");
            }
            _ => panic!("expected ExternalLibrary::Snapshot"),
        }

        let scan = Cli::try_parse_from([
            "monarr",
            "-c",
            "/tmp/private.toml",
            "external-library",
            "scan",
            "--provider",
            "emby",
            "--server",
            "srv-1",
            "--library",
            "lib-1",
            "--viewer",
            "usr-1",
            "--origin",
            "https://media.example.com",
            "--token-stdin",
        ])
        .expect("external-library scan should parse");
        match scan.command {
            Commands::ExternalLibrary {
                action:
                    external_library::ExternalLibraryCommands::Scan {
                        scope,
                        origin,
                        token_stdin,
                        include_watch_state,
                    },
            } => {
                assert_eq!(scope.provider, external_library::ProviderArg::Emby);
                assert_eq!(origin, "https://media.example.com");
                assert!(token_stdin);
                assert!(!include_watch_state);
            }
            _ => panic!("expected ExternalLibrary::Scan"),
        }

        let refresh = Cli::try_parse_from([
            "monarr",
            "-c",
            "/tmp/private.toml",
            "external-library",
            "refresh",
            "--provider",
            "jellyfin",
            "--server",
            "srv-1",
            "--library",
            "lib-1",
            "--viewer",
            "usr-1",
            "--origin",
            "http://127.0.0.1:8096",
            "--token-stdin",
            "--allow-refresh",
            "--item",
            "item-1",
            "--source",
            "src-1",
            "--revision",
            "rev-1",
        ])
        .expect("external-library refresh should parse");
        match refresh.command {
            Commands::ExternalLibrary {
                action:
                    external_library::ExternalLibraryCommands::Refresh {
                        allow_refresh,
                        item,
                        source,
                        revision,
                        ..
                    },
            } => {
                assert!(allow_refresh);
                assert_eq!(item, "item-1");
                assert_eq!(source, "src-1");
                assert_eq!(revision, "rev-1");
            }
            _ => panic!("expected ExternalLibrary::Refresh"),
        }

        assert!(Cli::try_parse_from(["monarr", "external-library", "snapshot"]).is_err());
        assert!(Cli::try_parse_from([
            "monarr",
            "external-library",
            "snapshot",
            "--provider",
            "plex",
            "--server",
            "srv-1",
            "--library",
            "lib-1",
            "--viewer",
            "usr-1",
        ])
        .is_err());
        assert!(Cli::try_parse_from([
            "monarr",
            "external-library",
            "scan",
            "--provider",
            "jellyfin",
            "--server",
            "srv-1",
            "--library",
            "lib-1",
            "--viewer",
            "usr-1",
            "--origin",
            "https://media.example.com",
            "--token",
            "secret",
        ])
        .is_err());
    }

    #[test]
    fn secrets_dispatch_selects_local_runtime_only_for_non_verifying_and_offline_actions() {
        assert!(secrets_action_uses_local_runtime(&SecretsCommands::List));
        assert!(secrets_action_uses_local_runtime(
            &SecretsCommands::Delete {
                key: "btn.api_key".into(),
            }
        ));
        assert!(secrets_action_uses_local_runtime(&SecretsCommands::Set {
            key: "btn.api_key".into(),
            label: None,
            from_stdin: true,
            verify: false,
        }));
        assert!(!secrets_action_uses_local_runtime(&SecretsCommands::Set {
            key: "btn.api_key".into(),
            label: None,
            from_stdin: true,
            verify: true,
        }));
        assert!(!secrets_action_uses_local_runtime(
            &SecretsCommands::ImportBtnFromProwlarr {
                from_file: None,
                dry_run: false,
                verify: false,
            }
        ));
        assert!(secrets_action_uses_local_runtime(
            &SecretsCommands::ImportBtnFromProwlarr {
                from_file: Some(PathBuf::from("/tmp/prowlarr.json")),
                dry_run: false,
                verify: false,
            }
        ));
        assert!(!secrets_action_uses_local_runtime(
            &SecretsCommands::ImportBtnFromProwlarr {
                from_file: Some(PathBuf::from("/tmp/prowlarr.json")),
                dry_run: true,
                verify: true,
            }
        ));
        assert!(secrets_action_uses_local_runtime(
            &SecretsCommands::ExtractPasskey {
                torrent: Some(PathBuf::from("/tmp/example.torrent")),
                announce_url_stdin: false,
                from_transfers: false,
                tracker: None,
                info_hash: None,
                key: None,
                label: None,
                overwrite: false,
            }
        ));
        assert!(secrets_action_uses_local_runtime(
            &SecretsCommands::ExtractPasskey {
                torrent: None,
                announce_url_stdin: true,
                from_transfers: false,
                tracker: None,
                info_hash: None,
                key: None,
                label: None,
                overwrite: false,
            }
        ));
        assert!(!secrets_action_uses_local_runtime(
            &SecretsCommands::ExtractPasskey {
                torrent: None,
                announce_url_stdin: false,
                from_transfers: true,
                tracker: None,
                info_hash: None,
                key: None,
                label: None,
                overwrite: false,
            }
        ));
    }

    #[test]
    fn extract_passkey_payload_honors_overwrite_flag() {
        let no_overwrite = build_extract_passkey_payload(
            "torrent_base64",
            serde_json::json!("AAAA"),
            Some("tracker.btn.passkey".into()),
            None,
            false,
        );
        assert_eq!(no_overwrite["overwrite"], false);

        let with_overwrite = build_extract_passkey_payload(
            "announce_url",
            serde_json::json!("https://tracker.example/announce?passkey=abc"),
            None,
            Some("Demo".into()),
            true,
        );
        assert_eq!(with_overwrite["overwrite"], true);
    }

    #[tokio::test]
    async fn recover_sqlite_database_rejects_fk_violation_without_replacing_destination() {
        let dir = std::env::temp_dir().join(format!("monarr-db-recover-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let source = dir.join("orphan.db");
        let destination = dir.join("previous.db");
        {
            let conn = monarr_db::rusqlite::Connection::open(&source).unwrap();
            conn.execute_batch(
                "PRAGMA foreign_keys=OFF;
                 CREATE TABLE parent(id INTEGER PRIMARY KEY);
                 CREATE TABLE child(parent_id INTEGER REFERENCES parent(id));
                 INSERT INTO child VALUES(9);",
            )
            .unwrap();
        }
        let before = std::fs::read(&source).unwrap();
        std::fs::write(&destination, b"last verified recovery").unwrap();
        let result = recover_sqlite_database(&source, &destination, true).await;
        let preserved = std::fs::read(&destination).unwrap();
        let after = std::fs::read(&source).unwrap();
        let staged = std::fs::read_dir(&dir).unwrap().any(|entry| {
            entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".monarr-recover-")
        });
        std::fs::remove_dir_all(dir).unwrap();
        let err = result.unwrap_err().to_string();
        assert!(err.contains("foreign_key_check"), "{err}");
        assert_eq!(before, after);
        assert_eq!(preserved, b"last verified recovery");
        assert!(!staged);
    }

    #[tokio::test]
    async fn recover_sqlite_database_salvages_corrupt_index_read_only() {
        struct CleanupDir(PathBuf);
        impl Drop for CleanupDir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let dir = std::env::temp_dir().join(format!("monarr-db-recover-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let _guard = CleanupDir(dir.clone());

        let db_path = dir.join("monarr.db");
        let recovered_path = dir.join("monarr.recovered.db");
        let (root_page, page_size): (i64, usize) = {
            let db = monarr_db::Database::open(&db_path).expect("create db");
            db.set_kv("recover.sentinel", &serde_json::json!("preserved-42"))
                .await
                .unwrap();
            let rp_ps = db
                .with_conn(|conn| {
                    let rp: i64 = conn
                        .query_row(
                            "SELECT rootpage FROM sqlite_master WHERE type = 'index' AND name = 'idx_mcp_audit_created'",
                            [],
                            |r| r.get(0),
                        )
                        .map_err(|e| monarr_core::MonarrError::Database(e.to_string()))?;
                    let ps: i64 = conn
                        .query_row("PRAGMA page_size;", [], |r| r.get(0))
                        .map_err(|e| monarr_core::MonarrError::Database(e.to_string()))?;
                    Ok((rp, usize::try_from(ps).unwrap_or(4096)))
                })
                .await
                .unwrap();
            db.checkpoint_truncate().await.unwrap();
            drop(db);
            rp_ps
        };

        // Flip B-tree header bytes on `idx_mcp_audit_created` so normal Database::open fails closed
        // while `kv_settings` remains intact for read-only salvage.
        let mut raw = std::fs::read(&db_path).unwrap();
        let page_offset = usize::try_from(root_page - 1).unwrap() * page_size;
        assert!(page_offset + 16 <= raw.len());
        raw[page_offset] = 0xFF;
        raw[page_offset + 1] = 0xFF;
        raw[page_offset + 5] = 0xFF;
        std::fs::write(&db_path, &raw).unwrap();
        assert!(
            monarr_db::Database::open(&db_path).is_err(),
            "corrupted DB should fail closed on normal open"
        );

        let report = recover_sqlite_database(&db_path, &recovered_path, false)
            .await
            .expect("recovery should salvage readable tables");
        assert_eq!(report["ok"], true);
        assert!(report["tables_recovered"].as_u64().unwrap_or(0) >= 1);

        let reopened =
            monarr_db::Database::open(&recovered_path).expect("recovered DB should open cleanly");
        assert_eq!(
            reopened.get_kv("recover.sentinel").await.unwrap(),
            Some(serde_json::json!("preserved-42"))
        );

        // Refuses overwriting source DB in place.
        assert!(recover_sqlite_database(&db_path, &db_path, true)
            .await
            .is_err());
    }

    #[cfg(feature = "bt-external")]
    #[test]
    fn transfer_check_cli_accepts_no_args_and_rejects_extra_args() {
        let parsed = Cli::try_parse_from(["monarr", "transfer-check"])
            .expect("transfer-check should parse with no args");
        assert!(matches!(parsed.command, Commands::TransferCheck));
        assert!(Cli::try_parse_from(["monarr", "transfer-check", "--extra"]).is_err());
        assert!(Cli::try_parse_from(["monarr", "transfer-check", "positional"]).is_err());
    }

    #[test]
    fn make_and_edit_torrent_cli_support_v2_hybrid_and_preview() {
        let make_v2 = Cli::try_parse_from([
            "monarr",
            "make-torrent",
            "/tmp/media",
            "--format",
            "v2",
            "--allow-bep52",
            "--piece-length",
            "262144",
            "--comment",
            "cli-v2",
        ])
        .expect("make-torrent v2 flags");
        assert!(matches!(
            make_v2.command,
            Commands::MakeTorrent {
                allow_bep52: true,
                ..
            }
        ));

        let edit_preview = Cli::try_parse_from([
            "monarr",
            "edit-torrent",
            "/tmp/release.torrent",
            "--announce",
            "https://new.example/announce",
            "--preview",
        ])
        .expect("edit-torrent preview flags");
        assert!(matches!(
            edit_preview.command,
            Commands::EditTorrent { preview: true, .. }
        ));
    }

    #[test]
    fn helper_check_cli_accepts_config_and_rejects_extra_args() {
        let parsed =
            Cli::try_parse_from(["monarr", "--config", "/tmp/monarr.toml", "helper-check"])
                .expect("helper-check should parse with --config");
        assert_eq!(parsed.config, PathBuf::from("/tmp/monarr.toml"));
        assert!(matches!(parsed.command, Commands::HelperCheck));

        let default_parsed = Cli::try_parse_from(["monarr", "helper-check"])
            .expect("helper-check should parse with default config");
        assert!(matches!(default_parsed.command, Commands::HelperCheck));

        assert!(Cli::try_parse_from(["monarr", "helper-check", "--extra"]).is_err());
        assert!(Cli::try_parse_from(["monarr", "helper-check", "positional"]).is_err());
    }

    #[cfg(all(unix, feature = "reader-check"))]
    #[test]
    fn reader_worker_cli_accepts_kind_and_optional_extract_page() {
        let manifest_only = Cli::try_parse_from(["monarr", "reader-worker", "--kind", "cbz"])
            .expect("reader-worker should parse without --extract-page");
        assert!(matches!(
            manifest_only.command,
            Commands::ReaderWorker {
                kind: crate::reader_check::ReaderKind::Cbz,
                extract_page: None
            }
        ));

        let with_extract = Cli::try_parse_from([
            "monarr",
            "reader-worker",
            "--kind",
            "cbz",
            "--extract-page",
            "3",
        ])
        .expect("reader-worker should parse with --extract-page");
        assert!(matches!(
            with_extract.command,
            Commands::ReaderWorker {
                kind: crate::reader_check::ReaderKind::Cbz,
                extract_page: Some(3)
            }
        ));

        assert!(Cli::try_parse_from([
            "monarr",
            "reader-worker",
            "--kind",
            "cbz",
            "--extract-page"
        ])
        .is_err());
    }

    #[test]
    fn rc19_cli_flags_and_dry_run_defaults() {
        use crate::{CollectionsCommands, TransitionCommands};
        let cut =
            Cli::try_parse_from(["monarr", "transition", "cutover", "--compat-shims", "false"])
                .expect("cutover --compat-shims false must parse");
        assert!(matches!(
            cut.command,
            Commands::Transition {
                action: TransitionCommands::Cutover {
                    compat_shims: false,
                    ..
                }
            }
        ));
        let reset = Cli::try_parse_from(["monarr", "collections", "overlays-reset"])
            .expect("overlays-reset parses");
        assert!(matches!(
            reset.command,
            Commands::Collections {
                action: CollectionsCommands::OverlaysReset { apply: false, .. }
            }
        ));
        let stop = Cli::try_parse_from(["monarr", "qbit", "stop"]).expect("qbit stop parses");
        assert!(matches!(
            stop.command,
            Commands::Qbit {
                action: QbitCommands::Stop { apply: false, .. }
            }
        ));
        let rb = Cli::try_parse_from(["monarr", "qbit", "rollback"]).expect("qbit rollback parses");
        assert!(matches!(
            rb.command,
            Commands::Qbit {
                action: QbitCommands::Rollback { apply: false, .. }
            }
        ));
    }

    #[cfg(feature = "media-books")]
    #[test]
    fn readarr_preview_cli_parses_required_and_optional_flags() {
        let dry_run = Cli::try_parse_from([
            "monarr",
            "readarr-preview",
            "--snapshot",
            "/tmp/readarr.db",
            "--source-instance",
            "readarr-main",
        ])
        .expect("readarr-preview should parse without --stage-dir");
        assert!(matches!(
            dry_run.command,
            Commands::ReadarrPreview {
                ref snapshot,
                ref source_instance,
                stage_dir: None,
            } if snapshot == &PathBuf::from("/tmp/readarr.db") && source_instance == "readarr-main"
        ));

        let staged = Cli::try_parse_from([
            "monarr",
            "readarr-preview",
            "--snapshot",
            "/tmp/readarr.db",
            "--source-instance",
            "readarr-main",
            "--stage-dir",
            "/tmp/readarr-stage",
        ])
        .expect("readarr-preview should parse with --stage-dir");
        assert!(matches!(
            staged.command,
            Commands::ReadarrPreview {
                ref snapshot,
                ref source_instance,
                stage_dir: Some(ref dir),
            } if snapshot == &PathBuf::from("/tmp/readarr.db")
                && source_instance == "readarr-main"
                && dir == &PathBuf::from("/tmp/readarr-stage")
        ));

        assert!(Cli::try_parse_from([
            "monarr",
            "readarr-preview",
            "--snapshot",
            "/tmp/readarr.db",
        ])
        .is_err());
        assert!(Cli::try_parse_from([
            "monarr",
            "readarr-preview",
            "--source-instance",
            "readarr-main",
        ])
        .is_err());
    }

    #[test]
    fn import_arr_cli_parses_snapshot_and_rejects_live_http_flags() {
        let dry_run = Cli::try_parse_from([
            "monarr",
            "import-arr",
            "--kind",
            "sonarr",
            "--snapshot",
            "/tmp/sonarr-series.json",
        ])
        .expect("import-arr should parse dry-run snapshot args");
        assert!(matches!(
            dry_run.command,
            Commands::ImportArr {
                ref kind,
                ref snapshot,
                apply: false,
            } if kind == "sonarr" && snapshot == &PathBuf::from("/tmp/sonarr-series.json")
        ));

        let applied = Cli::try_parse_from([
            "monarr",
            "-c",
            "/tmp/private.toml",
            "import-arr",
            "--kind",
            "radarr",
            "--snapshot",
            "/tmp/radarr-movies.json",
            "--apply",
        ])
        .expect("import-arr should parse --config and --apply");
        assert_eq!(applied.config, PathBuf::from("/tmp/private.toml"));
        assert!(matches!(
            applied.command,
            Commands::ImportArr {
                ref kind,
                ref snapshot,
                apply: true,
            } if kind == "radarr" && snapshot == &PathBuf::from("/tmp/radarr-movies.json")
        ));

        let prowlarr = Cli::try_parse_from([
            "monarr",
            "import-arr",
            "--kind",
            "prowlarr",
            "--snapshot",
            "/tmp/prowlarr-indexers.json",
        ])
        .expect("import-arr should parse prowlarr kind");
        assert!(matches!(
            prowlarr.command,
            Commands::ImportArr {
                ref kind,
                ref snapshot,
                apply: false,
            } if kind == "prowlarr" && snapshot == &PathBuf::from("/tmp/prowlarr-indexers.json")
        ));

        assert!(Cli::try_parse_from(["monarr", "import-arr", "--kind", "sonarr"]).is_err());
        assert!(Cli::try_parse_from([
            "monarr",
            "import-arr",
            "--snapshot",
            "/tmp/sonarr-series.json"
        ])
        .is_err());
        assert!(Cli::try_parse_from([
            "monarr",
            "import-arr",
            "--kind",
            "sonarr",
            "--snapshot",
            "/tmp/sonarr-series.json",
            "--url",
            "http://127.0.0.1:8989",
        ])
        .is_err());
        assert!(Cli::try_parse_from([
            "monarr",
            "import-arr",
            "--kind",
            "sonarr",
            "--snapshot",
            "/tmp/sonarr-series.json",
            "--api-key",
            "secret-key",
        ])
        .is_err());
    }

    #[cfg(feature = "media-library")]
    #[test]
    fn import_arr_summary_sanitizes_counts_without_paths_or_urls() {
        let now = chrono::Utc::now();
        let summary = monarr_media::import_arr::ArrImportSummary {
            source: "sonarr".to_string(),
            dry_run: true,
            discovered: 2,
            imported: 0,
            indexers: vec![serde_json::json!({
                "id": "prowlarr-1",
                "name": "ExampleTracker",
                "kind": "torznab",
                "url": "http://127.0.0.1:9696/1/api",
                "api_key": "[REDACTED]",
                "enabled": true,
            })],
            items: vec![monarr_core::CatalogItem {
                id: "item-1".to_string(),
                kind: monarr_core::MediaKind::Tv,
                title: "Severance".to_string(),
                year: Some(2022),
                external_id: Some("tt11280740".to_string()),
                monitored: true,
                quality_profile: "default".to_string(),
                root_path: PathBuf::from("/private/media/tv/Severance"),
                status: "available".to_string(),
                metadata_json: serde_json::json!({}),
                created_at: now,
                updated_at: now,
            }],
        };

        let sanitized = super::sanitize_arr_import_summary(&summary);
        assert_eq!(sanitized["source"], "sonarr");
        assert_eq!(sanitized["dry_run"], true);
        assert_eq!(sanitized["discovered"], 2);
        assert_eq!(sanitized["imported"], 0);
        assert_eq!(sanitized["items"], 1);
        assert_eq!(sanitized["indexers"], 1);

        let serialized = serde_json::to_string(&sanitized).unwrap();
        assert!(!serialized.contains("/private/media"));
        assert!(!serialized.contains("127.0.0.1"));
        assert!(!serialized.contains("Severance"));
    }

    #[test]
    fn review_video_cli_parses_valid_inputs_and_rejects_invalid_inputs() {
        let sonarr = Cli::try_parse_from([
            "monarr",
            "review-video",
            "--kind",
            "sonarr",
            "--snapshot",
            "/tmp/sonarr-series.json",
            "--root",
            "/tmp/tv",
        ])
        .expect("review-video should parse sonarr args");
        assert!(matches!(
            sonarr.command,
            Commands::ReviewVideo {
                ref kind,
                ref snapshot,
                ref root,
            } if kind == "sonarr"
                && snapshot == &PathBuf::from("/tmp/sonarr-series.json")
                && root == &PathBuf::from("/tmp/tv")
        ));

        let radarr = Cli::try_parse_from([
            "monarr",
            "review-video",
            "--kind",
            "radarr",
            "--snapshot",
            "/tmp/radarr-movies.json",
            "--root",
            "/tmp/movies",
        ])
        .expect("review-video should parse radarr args");
        assert!(matches!(
            radarr.command,
            Commands::ReviewVideo {
                ref kind,
                ref snapshot,
                ref root,
            } if kind == "radarr"
                && snapshot == &PathBuf::from("/tmp/radarr-movies.json")
                && root == &PathBuf::from("/tmp/movies")
        ));

        // Invalid --kind values
        assert!(Cli::try_parse_from([
            "monarr",
            "review-video",
            "--kind",
            "prowlarr",
            "--snapshot",
            "/tmp/prowlarr.json",
            "--root",
            "/tmp/tv",
        ])
        .is_err());
        assert!(Cli::try_parse_from([
            "monarr",
            "review-video",
            "--kind",
            "unknown",
            "--snapshot",
            "/tmp/snap.json",
            "--root",
            "/tmp/tv",
        ])
        .is_err());

        // Missing required flags
        assert!(Cli::try_parse_from([
            "monarr",
            "review-video",
            "--snapshot",
            "/tmp/snap.json",
            "--root",
            "/tmp/tv",
        ])
        .is_err());
        assert!(Cli::try_parse_from([
            "monarr",
            "review-video",
            "--kind",
            "sonarr",
            "--root",
            "/tmp/tv",
        ])
        .is_err());
        assert!(Cli::try_parse_from([
            "monarr",
            "review-video",
            "--kind",
            "sonarr",
            "--snapshot",
            "/tmp/snap.json",
        ])
        .is_err());

        // Disallowed mutation, network, and credential flags
        assert!(Cli::try_parse_from([
            "monarr",
            "review-video",
            "--kind",
            "sonarr",
            "--snapshot",
            "/tmp/snap.json",
            "--root",
            "/tmp/tv",
            "--apply",
        ])
        .is_err());
        assert!(Cli::try_parse_from([
            "monarr",
            "review-video",
            "--kind",
            "sonarr",
            "--snapshot",
            "/tmp/snap.json",
            "--root",
            "/tmp/tv",
            "--url",
            "http://127.0.0.1:8989",
        ])
        .is_err());
        assert!(Cli::try_parse_from([
            "monarr",
            "review-video",
            "--kind",
            "sonarr",
            "--snapshot",
            "/tmp/snap.json",
            "--root",
            "/tmp/tv",
            "--api-key",
            "secret-key",
        ])
        .is_err());
    }

    #[cfg(feature = "media-library")]
    #[test]
    fn review_video_summary_sanitizes_counts_and_sets_dry_run() {
        let summary = super::sanitize_video_review_summary(
            monarr_media::import_arr::ArrSourceKind::Sonarr,
            3,
            12,
            2,
        );
        assert_eq!(summary["kind"], "sonarr");
        assert_eq!(summary["titles"], 3);
        assert_eq!(summary["files"], 12);
        assert_eq!(summary["quality_profiles"], 2);
        assert_eq!(summary["dry_run"], true);
    }

    #[test]
    fn migrate_video_cli_parses_subcommands_and_rejects_invalid_flags() {
        let rev = Cli::try_parse_from([
            "monarr",
            "-c",
            "/tmp/monarr.toml",
            "migrate-video",
            "review",
            "--kind",
            "sonarr",
            "--root",
            "/tmp/tv",
            "--snapshot",
            "/tmp/sonarr.json",
        ])
        .expect("migrate-video review should parse");
        assert!(matches!(
            rev.command,
            Commands::MigrateVideo {
                action: MigrateVideoCommands::Review {
                    ref kind,
                    ref root,
                    ref snapshot,
                }
            } if kind == "sonarr"
                && root == &PathBuf::from("/tmp/tv")
                && snapshot == &PathBuf::from("/tmp/sonarr.json")
        ));

        let app = Cli::try_parse_from([
            "monarr",
            "migrate-video",
            "apply",
            "--plan",
            "mig-radarr-1234",
            "--kind",
            "radarr",
            "--root",
            "/tmp/movies",
            "--snapshot",
            "/tmp/radarr.json",
        ])
        .expect("migrate-video apply should parse");
        assert!(matches!(
            app.command,
            Commands::MigrateVideo {
                action: MigrateVideoCommands::Apply {
                    ref plan,
                    ref kind,
                    ref root,
                    ref snapshot,
                }
            } if plan == "mig-radarr-1234"
                && kind == "radarr"
                && root == &PathBuf::from("/tmp/movies")
                && snapshot == &PathBuf::from("/tmp/radarr.json")
        ));

        let rev_undo = Cli::try_parse_from([
            "monarr",
            "migrate-video",
            "reverse",
            "--plan",
            "mig-radarr-1234",
        ])
        .expect("migrate-video reverse should parse");
        assert!(matches!(
            rev_undo.command,
            Commands::MigrateVideo {
                action: MigrateVideoCommands::Reverse { ref plan }
            } if plan == "mig-radarr-1234"
        ));

        assert!(Cli::try_parse_from([
            "monarr",
            "migrate-video",
            "review",
            "--kind",
            "prowlarr",
            "--root",
            "/tmp/tv",
            "--snapshot",
            "/tmp/p.json",
        ])
        .is_err());
        assert!(Cli::try_parse_from([
            "monarr",
            "migrate-video",
            "apply",
            "--kind",
            "sonarr",
            "--root",
            "/tmp/tv",
            "--snapshot",
            "/tmp/s.json",
        ])
        .is_err());
        assert!(Cli::try_parse_from([
            "monarr",
            "migrate-video",
            "review",
            "--kind",
            "sonarr",
            "--root",
            "/tmp/tv",
            "--snapshot",
            "/tmp/s.json",
            "--url",
            "http://127.0.0.1:8989",
        ])
        .is_err());
    }

    #[cfg(feature = "media-library")]
    #[test]
    fn migrate_video_summaries_omit_paths_urls_and_titles() {
        let rev = monarr_media::import_arr::video_migration::DetachedVideoReviewSummary {
            plan_id: "mig-sonarr-abc".into(),
            kind: "sonarr".into(),
            state: "reviewed".into(),
            source_digest: "a".repeat(64),
            canonical_root: "/secret/media/tv".into(),
            local_revision_before: "b".repeat(64),
            planned_items: 2,
            skipped_existing_items: 1,
            planned_nodes: 4,
            planned_files: 2,
            planned_rules: 3,
            dry_run: true,
        };
        let rev_json = super::sanitize_video_migration_review_summary(&rev);
        let rev_s = serde_json::to_string(&rev_json).unwrap();
        assert!(!rev_s.contains("/secret/media"));
        assert_eq!(rev_json["dry_run"], true);
        assert_eq!(rev_json["planned_items"], 2);

        let app = monarr_media::import_arr::video_migration::DetachedVideoApplySummary {
            plan_id: "mig-sonarr-abc".into(),
            kind: "sonarr".into(),
            state: "applied".into(),
            source_digest: "a".repeat(64),
            canonical_root: "/secret/media/tv".into(),
            local_revision_before: "b".repeat(64),
            local_revision_after: "c".repeat(64),
            idempotent_replay: false,
            applied_items: 2,
            skipped_existing_items: 1,
            applied_nodes: 4,
            applied_files: 2,
            applied_rules: 3,
            dry_run: false,
        };
        let app_json = super::sanitize_video_migration_apply_summary(&app);
        let app_s = serde_json::to_string(&app_json).unwrap();
        assert!(!app_s.contains("/secret/media"));
        assert_eq!(app_json["dry_run"], false);
        assert_eq!(app_json["applied_items"], 2);

        let undo = monarr_media::import_arr::video_migration::DetachedVideoReverseSummary {
            plan_id: "mig-sonarr-abc".into(),
            kind: "sonarr".into(),
            state: "reversed".into(),
            already_reversed: false,
            reversed_count: 5,
            preserved_modified: 1,
            preserved_in_use: 2,
            local_revision_after: "d".repeat(64),
        };
        let undo_json = super::sanitize_video_migration_reverse_summary(&undo);
        assert_eq!(undo_json["reversed_count"], 5);
        assert_eq!(undo_json["preserved_modified"], 1);
        assert_eq!(undo_json["preserved_in_use"], 2);
    }

    #[tokio::test]
    async fn import_btn_from_prowlarr_refuses_legacy_arr_sync_without_network_or_secret_lookup() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = Arc::clone(&hits);
        let srv = tokio::spawn(async move {
            while let Ok((_sock, _)) = listener.accept().await {
                hits_srv.fetch_add(1, Ordering::SeqCst);
            }
        });

        let dir = std::env::temp_dir().join(format!(
            "monarr-btn-prowlarr-retire-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let mut cfg = super::MonarrConfig::default();
        cfg.general.data_dir = dir.clone();
        cfg.general.db_path = Some(dir.join("monarr.db"));
        cfg.modules.web = false;
        cfg.arr_sync = vec![monarr_core::config::ArrSourceConfig {
            id: "prowlarr-legacy".into(),
            name: "Prowlarr".into(),
            kind: monarr_core::config::ArrAppKind::Prowlarr,
            url: format!("http://{addr}"),
            api_key: monarr_core::SecretString::new("prowlarr-secret-should-not-leak"),
            enabled: true,
            sync_indexers: true,
            sync_library: false,
        }];
        let rt = super::MonarrRuntime::build_for_local_secrets(cfg)
            .await
            .unwrap();

        let err = super::import_btn_from_prowlarr(&rt, None, false, false)
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("retired"), "unexpected error: {msg}");
        assert!(msg.contains("monarr secrets set btn.api_key --from-stdin"));
        assert!(msg.contains("monarr import-arr --kind prowlarr"));
        assert!(!msg.contains("prowlarr-secret-should-not-leak"));
        assert!(!msg.contains(&addr.to_string()));
        assert_eq!(hits.load(Ordering::SeqCst), 0);

        let url_err = super::import_btn_from_prowlarr(
            &rt,
            Some(std::path::Path::new(&format!(
                "http://{addr}/api/v1/indexer"
            ))),
            false,
            false,
        )
        .await
        .unwrap_err();
        assert!(url_err.to_string().contains("not a URL"));
        assert!(!url_err.to_string().contains(&addr.to_string()));
        assert_eq!(hits.load(Ordering::SeqCst), 0);

        srv.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn import_btn_from_prowlarr_from_file_supports_detached_export_and_rejects_unsafe_paths()
    {
        let dir =
            std::env::temp_dir().join(format!("monarr-btn-prowlarr-file-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut cfg = super::MonarrConfig::default();
        cfg.general.data_dir = dir.clone();
        cfg.general.db_path = Some(dir.join("monarr.db"));
        cfg.modules.web = false;
        let rt = super::MonarrRuntime::build_for_local_secrets(cfg)
            .await
            .unwrap();

        let export_path = dir.join("prowlarr-indexers.json");
        let raw_btn_key = "btn-detached-secret-key-9876543210";
        std::fs::write(
            &export_path,
            serde_json::to_vec(&serde_json::json!([{
                "id": 1,
                "name": "BroadcastheNet",
                "implementation": "BroadcastheNet",
                "fields": [{ "name": "apiKey", "value": raw_btn_key }]
            }]))
            .unwrap(),
        )
        .unwrap();

        #[cfg(unix)]
        {
            let link_path = dir.join("symlink-export.json");
            std::os::unix::fs::symlink(&export_path, &link_path).unwrap();
            let link_err = super::import_btn_from_prowlarr(&rt, Some(&link_path), false, false)
                .await
                .unwrap_err();
            assert!(link_err.to_string().contains("symlink"));
            assert!(!link_err.to_string().contains("symlink-export.json"));
        }

        let overlimit_path = dir.join("overlimit.json");
        {
            let f = std::fs::File::create(&overlimit_path).unwrap();
            f.set_len((super::MAX_DETACHED_PROWLARR_EXPORT_BYTES as u64) + 1)
                .unwrap();
        }
        let size_err = super::import_btn_from_prowlarr(&rt, Some(&overlimit_path), false, false)
            .await
            .unwrap_err();
        assert!(size_err.to_string().contains("16 MiB"));
        assert!(!size_err.to_string().contains("overlimit.json"));

        let dry = super::import_btn_from_prowlarr(&rt, Some(&export_path), true, false)
            .await
            .unwrap();
        assert_eq!(dry["status"], "dry_run");
        assert_eq!(dry["found"], true);
        assert_eq!(dry["key"], "btn.api_key");
        assert!(!dry.to_string().contains(raw_btn_key));
        assert!(rt
            .db
            .get_vault_secret_blob("btn.api_key")
            .await
            .unwrap()
            .is_none());

        let applied = super::import_btn_from_prowlarr(&rt, Some(&export_path), false, false)
            .await
            .unwrap();
        assert_eq!(applied["status"], "stored");
        assert_eq!(applied["key"], "btn.api_key");
        assert!(!applied.to_string().contains(raw_btn_key));
        let blob = rt
            .db
            .get_vault_secret_blob("btn.api_key")
            .await
            .unwrap()
            .expect("btn.api_key sealed in vault");
        let opened = rt
            .vault
            .open("btn.api_key", &blob.ciphertext, &blob.nonce)
            .unwrap();
        assert_eq!(opened.expose_secret(), raw_btn_key);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cli_parses_protocol_version_drain_and_db_migrate_and_telemetry_flags() {
        let pv = Cli::try_parse_from([
            "monarr",
            "make-torrent",
            "/tmp/media",
            "--protocol-version",
            "v2",
        ])
        .expect("make-torrent --protocol-version v2");
        assert!(matches!(
            pv.command,
            Commands::MakeTorrent {
                protocol_version: Some(ref v),
                ..
            } if v == "v2"
        ));

        let drain = Cli::try_parse_from(["monarr", "drain", "--wait", "--timeout-secs", "45"])
            .expect("drain --wait");
        assert!(matches!(
            drain.command,
            Commands::Drain {
                wait: true,
                timeout_secs: 45
            }
        ));

        let mig = Cli::try_parse_from(["monarr", "db", "migrate"]).expect("db migrate");
        assert!(matches!(
            mig.command,
            Commands::Db {
                action: DbCommands::Migrate
            }
        ));

        let bak_tel =
            Cli::try_parse_from(["monarr", "db", "backup", "/tmp/tel.bak", "--telemetry"])
                .expect("db backup --telemetry");
        assert!(matches!(
            bak_tel.command,
            Commands::Db {
                action: DbCommands::Backup {
                    telemetry: true,
                    ..
                }
            }
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn live_cli_socket_proxies_db_backup_check_secrets_drain_and_ffprobe_fallback_status() {
        let dir =
            std::env::temp_dir().join(format!("monarr-live-clisock-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut cfg = super::MonarrConfig::default();
        cfg.general.data_dir = dir.clone();
        cfg.general.db_path = Some(dir.join("monarr.db"));
        cfg.modules.web = false;
        cfg.media.ffprobe_bin = "/nonexistent/monarr-missing-ffprobe".into();

        let rt = std::sync::Arc::new(super::MonarrRuntime::build(cfg.clone()).await.unwrap());
        super::local_status::start(&rt).await.unwrap();

        let check_res =
            super::local_status::request(&cfg, super::local_status::LocalRequest::Check)
                .await
                .unwrap()
                .expect("proxied check");
        assert_eq!(check_res["proxied_via_cli_socket"], true);
        assert_eq!(check_res["db_healthy"], true);
        #[cfg(feature = "media-library")]
        {
            assert_eq!(check_res["media_probe"]["available"], true);
            assert_eq!(check_res["media_probe"]["degraded"], false);
            assert_eq!(check_res["media_probe"]["mode"], "native");
        }

        let main_bak = dir.join("hot-main.db");
        let bak_res = super::local_status::request(
            &cfg,
            super::local_status::LocalRequest::DbBackup {
                output: main_bak.clone(),
                telemetry: false,
            },
        )
        .await
        .unwrap()
        .expect("proxied main db backup");
        assert_eq!(bak_res["ok"], true);
        assert!(main_bak.is_file());

        let tel_bak = dir.join("hot-telemetry.db");
        let tel_bak_res = super::local_status::request(
            &cfg,
            super::local_status::LocalRequest::DbBackup {
                output: tel_bak.clone(),
                telemetry: true,
            },
        )
        .await
        .unwrap()
        .expect("proxied telemetry db backup");
        assert_eq!(tel_bak_res["ok"], true);
        assert!(tel_bak.is_file());

        let set_res = super::local_status::request(
            &cfg,
            super::local_status::LocalRequest::SecretsSet {
                key: "btn.api_key".into(),
                payload: serde_json::json!({ "value": "live-sock-secret-1234", "label": "BTN" }),
            },
        )
        .await
        .unwrap()
        .expect("proxied secrets set");
        assert_eq!(set_res["key"], "btn.api_key");

        let list_res =
            super::local_status::request(&cfg, super::local_status::LocalRequest::SecretsList)
                .await
                .unwrap()
                .expect("proxied secrets list");
        assert!(list_res.to_string().contains("btn.api_key"));

        let drain_res = super::local_status::request(
            &cfg,
            super::local_status::LocalRequest::Drain { stop_intake: true },
        )
        .await
        .unwrap()
        .expect("proxied drain");
        assert_eq!(drain_res["daemon_running"], true);
        assert_eq!(drain_res["ready_for_cutover"], true);

        let _ = rt.shutdown(std::time::Duration::from_secs(3)).await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn offline_vault_key_rotation_artwork_hmac_migration_and_local_status_dir_0700_work() {
        use monarr_kernel::ControlPlane as _;
        let dir = std::env::temp_dir().join(format!("monarr-rot-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let mut cfg = crate::MonarrConfig::default();
        cfg.general.data_dir = dir.clone();
        cfg.storage.download_roots = vec![dir.join("dl")];
        cfg.storage.media_roots = vec![dir.join("media")];
        cfg.storage.staging_dir = dir.join("stage");
        cfg.crossseed.link_dir = dir.join("links");
        cfg.usenet.download_dir = dir.join("usenet");

        let legacy_hmac = "legacy-artwork-hmac-secret-value-0123456789abcdef";
        {
            let db = monarr_db::Database::open(&cfg.resolved_db_path()).unwrap();
            db.set_kv("artwork.hmac_secret", &serde_json::json!(legacy_hmac))
                .await
                .unwrap();
        }

        {
            let rt = std::sync::Arc::new(
                crate::MonarrRuntime::build_for_local_secrets(cfg.clone())
                    .await
                    .unwrap(),
            );
            assert!(rt.db.get_kv("artwork.hmac_secret").await.unwrap().is_none());
            let hmac_blob = rt
                .db
                .get_vault_secret_blob("artwork.hmac_secret")
                .await
                .unwrap()
                .expect("artwork.hmac_secret must be sealed in secrets_vault");
            assert_eq!(
                rt.vault
                    .open(
                        "artwork.hmac_secret",
                        &hmac_blob.ciphertext,
                        &hmac_blob.nonce
                    )
                    .unwrap()
                    .expose_secret(),
                legacy_hmac
            );
            let listed = rt.secrets_list().await.unwrap();
            assert!(!listed["secrets"]
                .as_array()
                .unwrap()
                .iter()
                .any(|e| e["key"] == "artwork.hmac_secret"));
            assert!(rt.secrets_delete("artwork.hmac_secret").await.is_err());

            rt.secrets_set(
                "btn.api_key",
                serde_json::json!({ "value": "btn-secret-before-rotate", "verify": false }),
            )
            .await
            .unwrap();

            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                crate::local_status::start(&rt).await.unwrap();
                let parent_mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
                assert_eq!(
                    parent_mode, 0o700,
                    "local_status::start must enforce 0700 on socket parent directory before bind"
                );
            }

            let _ = rt.shutdown(std::time::Duration::from_secs(3)).await;
        }

        let report = super::rotate_vault_master_key_offline(&cfg, None)
            .await
            .unwrap();
        assert_eq!(report["ok"], true);
        assert!(report["rotated_secrets"].as_u64().unwrap() >= 2);

        let key_path = monarr_core::SecretVault::key_path_for(&dir);
        let bak_path = dir.join(".vault.key.bak");
        let new_vault = monarr_core::SecretVault::load_from_key_file(&key_path).unwrap();
        let old_vault = monarr_core::SecretVault::load_from_key_file(&bak_path).unwrap();

        let db = monarr_db::Database::open_readonly(&cfg.resolved_db_path()).unwrap();
        for (slot, expected_plain) in [
            ("artwork.hmac_secret", legacy_hmac),
            ("btn.api_key", "btn-secret-before-rotate"),
        ] {
            let blob = db
                .get_vault_secret_blob(slot)
                .await
                .unwrap()
                .expect("rotated slot must exist");
            assert!(
                old_vault.open(slot, &blob.ciphertext, &blob.nonce).is_err(),
                "old vault key must no longer decrypt rotated ciphertext for {slot}"
            );
            assert_eq!(
                new_vault
                    .open(slot, &blob.ciphertext, &blob.nonce)
                    .unwrap()
                    .expose_secret(),
                expected_plain
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn db_check_on_telemetry_preserves_sha256_and_db_check_telemetry_flag_passes() {
        let sha256_file = |p: &std::path::Path| -> Vec<u8> {
            let bytes = std::fs::read(p).expect("read db file for sha256");
            ring::digest::digest(&ring::digest::SHA256, &bytes)
                .as_ref()
                .to_vec()
        };

        let dir = std::env::temp_dir().join(format!("monarr-dbchk-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        let main_path = dir.join("monarr.db");
        let tel_path = dir.join("telemetry.db");
        {
            let _db = monarr_db::Database::open(&main_path).unwrap();
            let tdb = monarr_db::TelemetryDb::open(&tel_path).unwrap();
            tdb.flush().await.unwrap();
        }
        let main_sha = sha256_file(&main_path);
        let tel_sha = sha256_file(&tel_path);

        let mut wrong_cfg = crate::MonarrConfig::default();
        wrong_cfg.general.data_dir = dir.clone();
        wrong_cfg.general.db_path = Some(tel_path.clone());
        assert!(super::run_db_check(&wrong_cfg, false, false, false)
            .await
            .is_err());
        assert_eq!(sha256_file(&tel_path), tel_sha);

        let mut std_cfg = crate::MonarrConfig::default();
        std_cfg.general.data_dir = dir.clone();
        let (tel_report, tel_ok) = super::run_db_check(&std_cfg, true, false, true)
            .await
            .unwrap();
        assert!(tel_ok);
        assert_eq!(tel_report["database_kind"], "telemetry");
        assert_eq!(tel_report["read_only"], true);
        assert_eq!(sha256_file(&tel_path), tel_sha);

        let (main_report, main_ok) = super::run_db_check(&std_cfg, true, false, false)
            .await
            .unwrap();
        assert!(main_ok);
        assert_eq!(main_report["database_kind"], "monarr");
        assert_eq!(main_report["read_only"], true);
        assert_eq!(sha256_file(&main_path), main_sha);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
