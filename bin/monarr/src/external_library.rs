use crate::offline_input::{
    ensure_existing_db_file, load_existing_config, read_token_from_stdin_bounded,
};
use anyhow::{bail, Result};
use monarr_core::MonarrConfig;
use monarr_db::{Database, DatabaseOpenOptions};
use monarr_mediaserver::external::http::LibraryClient;
use monarr_mediaserver::external::{
    snapshot, Edition, ObservedPlayback, Provider, Scope, Snapshot,
};
use std::collections::{HashMap, HashSet};
use std::path::Path;

const MAX_IDENT_BYTES: usize = 128;

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum ProviderArg {
    Jellyfin,
    Emby,
}

impl From<ProviderArg> for Provider {
    fn from(value: ProviderArg) -> Self {
        match value {
            ProviderArg::Jellyfin => Provider::Jellyfin,
            ProviderArg::Emby => Provider::Emby,
        }
    }
}

impl ProviderArg {
    fn as_str(self) -> &'static str {
        match self {
            Self::Jellyfin => "jellyfin",
            Self::Emby => "emby",
        }
    }
}

#[derive(Debug, Clone, clap::Args)]
pub(crate) struct ScopeArgs {
    /// External media server provider: jellyfin | emby
    #[arg(long, value_enum)]
    pub(crate) provider: ProviderArg,
    /// Pinned external server identifier
    #[arg(long)]
    pub(crate) server: String,
    /// Pinned external library/parent identifier
    #[arg(long)]
    pub(crate) library: String,
    /// Pinned external viewer/user identifier
    #[arg(long)]
    pub(crate) viewer: String,
}

impl ScopeArgs {
    fn to_scope(&self) -> Result<Scope> {
        validate_ident("server", &self.server)?;
        validate_ident("library", &self.library)?;
        validate_ident("viewer", &self.viewer)?;
        Ok(Scope {
            provider: self.provider.into(),
            server: self.server.clone(),
            library: self.library.clone(),
            viewer: self.viewer.clone(),
        })
    }
}

#[derive(Debug, Clone, clap::Subcommand)]
pub(crate) enum ExternalLibraryCommands {
    /// Read the durable external library snapshot offline from an existing DB
    Snapshot {
        #[command(flatten)]
        scope: ScopeArgs,
    },
    /// Scan an external Jellyfin/Emby library scope and persist a durable snapshot
    Scan {
        #[command(flatten)]
        scope: ScopeArgs,
        /// External server origin URL (HTTPS, or http://127.0.0.1 / http://[::1] loopback)
        #[arg(long)]
        origin: String,
        /// Read external API token from stdin (bounded length, no CLI token flag or config)
        #[arg(long)]
        token_stdin: bool,
        /// Include opt-in aggregate watch-state observation during scan
        #[arg(long)]
        include_watch_state: bool,
    },
    /// Trigger a single idempotent targeted refresh for an item/source/revision
    Refresh {
        #[command(flatten)]
        scope: ScopeArgs,
        /// External server origin URL (HTTPS, or http://127.0.0.1 / http://[::1] loopback)
        #[arg(long)]
        origin: String,
        /// Read external API token from stdin (bounded length, no CLI token flag or config)
        #[arg(long)]
        token_stdin: bool,
        /// Explicit opt-in flag required to execute an external refresh
        #[arg(long)]
        allow_refresh: bool,
        /// Target item identifier
        #[arg(long)]
        item: String,
        /// Target media source identifier
        #[arg(long)]
        source: String,
        /// Idempotency revision identifier
        #[arg(long)]
        revision: String,
    },
}

/// Execute an opt-in external Jellyfin/Emby library CLI command without starting services.
pub(crate) async fn run(
    config_path: &Path,
    action: ExternalLibraryCommands,
) -> Result<serde_json::Value> {
    let cfg = load_existing_config(config_path)?;
    validate_mediaserver_enabled(&cfg)?;

    match action {
        ExternalLibraryCommands::Snapshot { scope } => run_snapshot(&cfg, &scope).await,
        ExternalLibraryCommands::Scan {
            scope,
            origin,
            token_stdin,
            include_watch_state,
        } => {
            validate_write_controls(&cfg, token_stdin, None)?;
            let parsed_scope = scope.to_scope()?;
            let token = read_token_from_stdin_bounded()?;
            let client = LibraryClient::new(parsed_scope.clone(), &origin, token, false)?
                .with_watch_state(include_watch_state);
            let db_path = cfg.resolved_db_path();
            let db = Database::open(&db_path)?;
            let snap = client.scan(&db, &parsed_scope).await?;
            Ok(sanitize_snapshot_response(
                "scan",
                scope.provider,
                Some(&snap),
            ))
        }
        ExternalLibraryCommands::Refresh {
            scope,
            origin,
            token_stdin,
            allow_refresh,
            item,
            source,
            revision,
        } => {
            validate_write_controls(&cfg, token_stdin, Some(allow_refresh))?;
            let parsed_scope = scope.to_scope()?;
            validate_ident("item", &item)?;
            validate_ident("source", &source)?;
            validate_revision(&revision)?;
            let edition = Edition { item, source };
            let db_path = cfg.resolved_db_path();
            ensure_existing_db_file(&db_path)?;
            let token = read_token_from_stdin_bounded()?;
            let client = LibraryClient::new(parsed_scope.clone(), &origin, token, true)?;
            let db = Database::open(&db_path)?;
            let delivered = client
                .refresh_once(&db, &parsed_scope, &edition, &revision)
                .await?;
            let snap = snapshot(&db, &parsed_scope).await?;
            Ok(sanitize_refresh_response(
                scope.provider,
                delivered,
                snap.as_ref(),
            ))
        }
    }
}

async fn run_snapshot(cfg: &MonarrConfig, scope_args: &ScopeArgs) -> Result<serde_json::Value> {
    let scope = scope_args.to_scope()?;
    let db_path = cfg.resolved_db_path();
    ensure_existing_db_file(&db_path)?;
    let db = Database::open_with_options(
        &db_path,
        DatabaseOpenOptions {
            read_only: true,
            allow_corrupt_readonly: false,
        },
    )?;
    let snap = snapshot(&db, &scope).await?;
    Ok(sanitize_snapshot_response(
        "snapshot",
        scope_args.provider,
        snap.as_ref(),
    ))
}

fn has_known_playback_fields(obs: &ObservedPlayback) -> bool {
    obs.played.is_some()
        || obs.play_count.is_some()
        || obs.position_ticks.is_some()
        || obs.last_played_at.is_some()
}

fn summarize_observed_playback(snap: &Snapshot) -> (Option<usize>, Option<usize>) {
    if !snap.complete || snap.observed.is_empty() || snap.items.is_empty() {
        return (None, None);
    }

    let mut observed_by_edition: HashMap<(&str, &str), &ObservedPlayback> =
        HashMap::with_capacity(snap.observed.len());
    for obs in &snap.observed {
        observed_by_edition
            .entry((obs.edition.item.as_str(), obs.edition.source.as_str()))
            .or_insert(obs);
    }

    let mut observed_count = 0usize;
    let mut played_count = 0usize;
    let mut all_have_explicit_played = true;
    let mut seen_editions = HashSet::with_capacity(snap.items.len());

    for edition in &snap.items {
        let key = (edition.item.as_str(), edition.source.as_str());
        if !seen_editions.insert(key) {
            continue;
        }
        match observed_by_edition.get(&key) {
            Some(obs) if has_known_playback_fields(obs) => {
                observed_count += 1;
                match obs.played {
                    Some(true) => played_count += 1,
                    Some(false) => {}
                    None => all_have_explicit_played = false,
                }
            }
            _ => {
                all_have_explicit_played = false;
            }
        }
    }

    if observed_count == 0 {
        return (None, None);
    }

    let played = all_have_explicit_played.then_some(played_count);
    (Some(observed_count), played)
}

fn sanitize_snapshot_response(
    action: &str,
    provider: ProviderArg,
    snap: Option<&Snapshot>,
) -> serde_json::Value {
    match snap {
        Some(s) => {
            let (observed_count, played_count) = summarize_observed_playback(s);
            serde_json::json!({
                "action": action,
                "provider": provider.as_str(),
                "present": true,
                "complete": s.complete,
                "generation": s.generation,
                "item_count": s.items.len(),
                "observed_count": observed_count,
                "played_count": played_count,
            })
        }
        None => serde_json::json!({
            "action": action,
            "provider": provider.as_str(),
            "present": false,
            "complete": false,
            "generation": serde_json::Value::Null,
            "item_count": 0,
            "observed_count": serde_json::Value::Null,
            "played_count": serde_json::Value::Null,
        }),
    }
}

fn sanitize_refresh_response(
    provider: ProviderArg,
    delivered: bool,
    snap: Option<&Snapshot>,
) -> serde_json::Value {
    serde_json::json!({
        "action": "refresh",
        "provider": provider.as_str(),
        "delivered": delivered,
        "complete": snap.is_some_and(|s| s.complete),
        "generation": snap.map(|s| s.generation),
        "item_count": snap.map_or(0, |s| s.items.len()),
    })
}

fn validate_mediaserver_enabled(cfg: &MonarrConfig) -> Result<()> {
    if !cfg.modules.mediaserver {
        bail!("mediaserver module is disabled in configuration");
    }
    Ok(())
}

fn validate_write_controls(
    cfg: &MonarrConfig,
    token_stdin: bool,
    allow_refresh: Option<bool>,
) -> Result<()> {
    validate_mediaserver_enabled(cfg)?;
    if cfg.general.lock_runtime_mutations {
        bail!("runtime mutations are locked in configuration");
    }
    if let Some(allowed) = allow_refresh {
        if !allowed {
            bail!("external library refresh requires explicit --allow-refresh");
        }
    }
    if !token_stdin {
        bail!("--token-stdin is required for external library operations");
    }
    Ok(())
}

fn validate_ident(field: &str, raw: &str) -> Result<()> {
    if raw.is_empty() || raw.len() > MAX_IDENT_BYTES {
        bail!("invalid {field} identifier length");
    }
    if raw == "." || raw == ".." || raw.contains("..") {
        bail!("invalid {field} identifier dot segment");
    }
    if !raw
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    {
        bail!("invalid {field} identifier characters");
    }
    Ok(())
}

fn validate_revision(revision: &str) -> Result<()> {
    if revision.trim().is_empty()
        || revision.len() > 256
        || revision.bytes().any(|b| b.is_ascii_control())
    {
        bail!("invalid refresh revision");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use monarr_db::rusqlite::params;
    use std::fs;
    use std::path::PathBuf;

    struct CleanupDir(PathBuf);
    impl Drop for CleanupDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn temp_dir(prefix: &str) -> CleanupDir {
        let dir = std::env::temp_dir().join(format!("{prefix}-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        CleanupDir(dir)
    }

    fn sample_scope_args(provider: ProviderArg) -> ScopeArgs {
        ScopeArgs {
            provider,
            server: "srv-secret-id".to_string(),
            library: "lib-secret-id".to_string(),
            viewer: "usr-secret-id".to_string(),
        }
    }

    #[tokio::test]
    async fn snapshot_missing_config_or_db_does_not_create_db() {
        let dir = temp_dir("monarr-extlib-missing");
        let missing_cfg = dir.0.join("missing.toml");
        let missing_db = dir.0.join("nested/monarr.db");

        let err = run(
            &missing_cfg,
            ExternalLibraryCommands::Snapshot {
                scope: sample_scope_args(ProviderArg::Jellyfin),
            },
        )
        .await
        .expect_err("missing config must fail closed");
        assert!(err.to_string().contains("configuration"));
        assert!(!missing_db.exists());

        let cfg_path = dir.0.join("private.toml");
        fs::write(
            &cfg_path,
            format!(
                "[general]\ndb_path = {:?}\n[modules]\nmediaserver = true\n",
                missing_db
            ),
        )
        .unwrap();

        let err = run(
            &cfg_path,
            ExternalLibraryCommands::Snapshot {
                scope: sample_scope_args(ProviderArg::Jellyfin),
            },
        )
        .await
        .expect_err("missing db must fail closed without creating db");
        assert!(err.to_string().contains("database"));
        assert!(!missing_db.exists());
        assert!(!dir.0.join("nested").exists());
    }

    #[tokio::test]
    async fn snapshot_reads_existing_db_offline_and_sanitizes_output() {
        let dir = temp_dir("monarr-extlib-snap");
        let db_path = dir.0.join("monarr.db");
        let cfg_path = dir.0.join("private.toml");

        {
            let db = Database::open(&db_path).expect("create test db");
            let snap = Snapshot {
                generation: 3,
                complete: true,
                items: vec![
                    Edition {
                        item: "item-raw-1".to_string(),
                        source: "src-raw-1".to_string(),
                    },
                    Edition {
                        item: "item-raw-2".to_string(),
                        source: "src-raw-2".to_string(),
                    },
                ],
                observed: Vec::new(),
            };
            let key = "mediaserver.external.snapshot.v1:jellyfin:srv-secret-id:lib-secret-id:usr-secret-id";
            let json_str = serde_json::to_string(&snap).unwrap();
            let now = Utc::now().to_rfc3339();
            db.with_conn(move |conn| {
                conn.execute(
                    "INSERT INTO kv_settings (key, value_json, updated_at) VALUES (?1, ?2, ?3)",
                    params![key, json_str, now],
                )
                .map_err(|e| monarr_core::MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await
            .unwrap();
        }

        fs::write(
            &cfg_path,
            format!(
                "[general]\ndb_path = {:?}\nlock_runtime_mutations = true\n[modules]\nmediaserver = true\n",
                db_path
            ),
        )
        .unwrap();

        let out = run(
            &cfg_path,
            ExternalLibraryCommands::Snapshot {
                scope: sample_scope_args(ProviderArg::Jellyfin),
            },
        )
        .await
        .expect("offline snapshot should succeed even when mutations are locked");

        assert_eq!(out["action"], "snapshot");
        assert_eq!(out["provider"], "jellyfin");
        assert_eq!(out["present"], true);
        assert_eq!(out["complete"], true);
        assert_eq!(out["generation"], 3);
        assert_eq!(out["item_count"], 2);
        assert_eq!(out["observed_count"], serde_json::Value::Null);
        assert_eq!(out["played_count"], serde_json::Value::Null);

        let serialized = serde_json::to_string(&out).unwrap();
        for raw_secret in [
            "srv-secret-id",
            "lib-secret-id",
            "usr-secret-id",
            "item-raw-1",
            "src-raw-1",
        ] {
            assert!(
                !serialized.contains(raw_secret),
                "output leaked raw id: {raw_secret}"
            );
        }
    }

    #[test]
    fn guards_fail_closed_on_disabled_module_locked_mutations_and_missing_flags() {
        let mut cfg = MonarrConfig::default();
        cfg.modules.mediaserver = false;
        assert!(validate_mediaserver_enabled(&cfg).is_err());
        assert!(validate_write_controls(&cfg, true, Some(true)).is_err());

        cfg.modules.mediaserver = true;
        cfg.general.lock_runtime_mutations = true;
        assert!(validate_write_controls(&cfg, true, None).is_err());
        assert!(validate_write_controls(&cfg, true, Some(true)).is_err());

        cfg.general.lock_runtime_mutations = false;
        assert!(validate_write_controls(&cfg, false, None).is_err());
        assert!(validate_write_controls(&cfg, true, Some(false)).is_err());
        assert!(validate_write_controls(&cfg, true, None).is_ok());
        assert!(validate_write_controls(&cfg, true, Some(true)).is_ok());
    }

    #[test]
    fn sanitize_snapshot_response_computes_safe_aggregate_watch_summary() {
        let e1 = Edition {
            item: "item-raw-1".to_string(),
            source: "src-raw-1".to_string(),
        };
        let e2 = Edition {
            item: "item-raw-2".to_string(),
            source: "src-raw-2".to_string(),
        };

        let complete_all_played = Snapshot {
            generation: 5,
            complete: true,
            items: vec![e1.clone(), e2.clone()],
            observed: vec![
                ObservedPlayback {
                    edition: e1.clone(),
                    played: Some(true),
                    play_count: Some(7),
                    position_ticks: Some(12345),
                    last_played_at: Some(Utc::now()),
                },
                ObservedPlayback {
                    edition: e2.clone(),
                    played: Some(false),
                    play_count: Some(0),
                    position_ticks: Some(999),
                    last_played_at: None,
                },
            ],
        };
        let out =
            sanitize_snapshot_response("scan", ProviderArg::Jellyfin, Some(&complete_all_played));
        assert_eq!(out["observed_count"], 2);
        assert_eq!(out["played_count"], 1);
        let serialized = serde_json::to_string(&out).unwrap();
        for forbidden in [
            "item-raw-1",
            "src-raw-1",
            "item-raw-2",
            "src-raw-2",
            "play_count",
            "position_ticks",
            "last_played_at",
            "12345",
            "999",
            "7",
        ] {
            assert!(
                !serialized.contains(forbidden),
                "summary leaked raw field or value: {forbidden}"
            );
        }

        // Unknown played status on one item must keep played_count null (never infer from play_count).
        let partial_played_status = Snapshot {
            generation: 6,
            complete: true,
            items: vec![e1.clone(), e2.clone()],
            observed: vec![
                ObservedPlayback {
                    edition: e1.clone(),
                    played: Some(true),
                    play_count: Some(1),
                    position_ticks: None,
                    last_played_at: None,
                },
                ObservedPlayback {
                    edition: e2.clone(),
                    played: None,
                    play_count: Some(4),
                    position_ticks: None,
                    last_played_at: None,
                },
            ],
        };
        let out =
            sanitize_snapshot_response("snapshot", ProviderArg::Emby, Some(&partial_played_status));
        assert_eq!(out["observed_count"], 2);
        assert_eq!(out["played_count"], serde_json::Value::Null);

        // Partial observation coverage must keep played_count null.
        let partial_coverage = Snapshot {
            generation: 7,
            complete: true,
            items: vec![e1.clone(), e2.clone()],
            observed: vec![ObservedPlayback {
                edition: e1.clone(),
                played: Some(true),
                play_count: Some(2),
                position_ticks: None,
                last_played_at: None,
            }],
        };
        let out =
            sanitize_snapshot_response("snapshot", ProviderArg::Jellyfin, Some(&partial_coverage));
        assert_eq!(out["observed_count"], 1);
        assert_eq!(out["played_count"], serde_json::Value::Null);

        // Incomplete snapshot must return null for both summary counts.
        let incomplete = Snapshot {
            generation: 8,
            complete: false,
            items: vec![e1, e2],
            observed: complete_all_played.observed.clone(),
        };
        let out = sanitize_snapshot_response("scan", ProviderArg::Jellyfin, Some(&incomplete));
        assert_eq!(out["observed_count"], serde_json::Value::Null);
        assert_eq!(out["played_count"], serde_json::Value::Null);

        // Absent snapshot must return null for both summary counts.
        let absent = sanitize_snapshot_response("snapshot", ProviderArg::Jellyfin, None);
        assert_eq!(absent["observed_count"], serde_json::Value::Null);
        assert_eq!(absent["played_count"], serde_json::Value::Null);
    }

    #[tokio::test]
    async fn snapshot_with_observed_reads_db_offline_without_leaking_raw_playback() {
        let dir = temp_dir("monarr-extlib-snap-obs");
        let db_path = dir.0.join("monarr.db");
        let cfg_path = dir.0.join("private.toml");

        {
            let db = Database::open(&db_path).expect("create test db");
            let e1 = Edition {
                item: "item-raw-1".to_string(),
                source: "src-raw-1".to_string(),
            };
            let e2 = Edition {
                item: "item-raw-2".to_string(),
                source: "src-raw-2".to_string(),
            };
            let snap = Snapshot {
                generation: 9,
                complete: true,
                items: vec![e1.clone(), e2.clone()],
                observed: vec![
                    ObservedPlayback {
                        edition: e1,
                        played: Some(true),
                        play_count: Some(42),
                        position_ticks: Some(987654),
                        last_played_at: Some(Utc::now()),
                    },
                    ObservedPlayback {
                        edition: e2,
                        played: Some(false),
                        play_count: Some(0),
                        position_ticks: Some(0),
                        last_played_at: None,
                    },
                ],
            };
            let key = "mediaserver.external.snapshot.v1:jellyfin:srv-secret-id:lib-secret-id:usr-secret-id";
            let json_str = serde_json::to_string(&snap).unwrap();
            let now = Utc::now().to_rfc3339();
            db.with_conn(move |conn| {
                conn.execute(
                    "INSERT INTO kv_settings (key, value_json, updated_at) VALUES (?1, ?2, ?3)",
                    params![key, json_str, now],
                )
                .map_err(|e| monarr_core::MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await
            .unwrap();
        }

        fs::write(
            &cfg_path,
            format!(
                "[general]\ndb_path = {:?}\nlock_runtime_mutations = true\n[modules]\nmediaserver = true\n",
                db_path
            ),
        )
        .unwrap();

        let out = run(
            &cfg_path,
            ExternalLibraryCommands::Snapshot {
                scope: sample_scope_args(ProviderArg::Jellyfin),
            },
        )
        .await
        .expect("offline snapshot with observations should succeed");

        assert_eq!(out["observed_count"], 2);
        assert_eq!(out["played_count"], 1);

        let serialized = serde_json::to_string(&out).unwrap();
        for forbidden in [
            "srv-secret-id",
            "lib-secret-id",
            "usr-secret-id",
            "item-raw-1",
            "src-raw-1",
            "item-raw-2",
            "src-raw-2",
            "42",
            "987654",
            "play_count",
            "position_ticks",
            "last_played_at",
        ] {
            assert!(
                !serialized.contains(forbidden),
                "offline snapshot leaked forbidden value: {forbidden}"
            );
        }
    }

    #[test]
    fn cli_parser_supports_scan_include_watch_state_and_denies_other_flags() {
        use clap::Parser as _;

        #[derive(Debug, clap::Parser)]
        struct TestCli {
            #[command(subcommand)]
            cmd: ExternalLibraryCommands,
        }

        let scan_default = TestCli::try_parse_from([
            "ext",
            "scan",
            "--provider",
            "jellyfin",
            "--server",
            "srv1",
            "--library",
            "lib1",
            "--viewer",
            "usr1",
            "--origin",
            "https://media.example.com",
            "--token-stdin",
        ])
        .expect("scan without --include-watch-state should parse");
        match scan_default.cmd {
            ExternalLibraryCommands::Scan {
                include_watch_state,
                ..
            } => assert!(!include_watch_state),
            _ => panic!("expected Scan"),
        }

        let scan_opt_in = TestCli::try_parse_from([
            "ext",
            "scan",
            "--provider",
            "emby",
            "--server",
            "srv1",
            "--library",
            "lib1",
            "--viewer",
            "usr1",
            "--origin",
            "https://media.example.com",
            "--token-stdin",
            "--include-watch-state",
        ])
        .expect("scan with --include-watch-state should parse");
        match scan_opt_in.cmd {
            ExternalLibraryCommands::Scan {
                include_watch_state,
                ..
            } => assert!(include_watch_state),
            _ => panic!("expected Scan"),
        }

        assert!(TestCli::try_parse_from([
            "ext",
            "snapshot",
            "--provider",
            "jellyfin",
            "--server",
            "srv1",
            "--library",
            "lib1",
            "--viewer",
            "usr1",
            "--include-watch-state",
        ])
        .is_err());

        assert!(TestCli::try_parse_from([
            "ext",
            "refresh",
            "--provider",
            "jellyfin",
            "--server",
            "srv1",
            "--library",
            "lib1",
            "--viewer",
            "usr1",
            "--origin",
            "https://media.example.com",
            "--token-stdin",
            "--allow-refresh",
            "--item",
            "i1",
            "--source",
            "s1",
            "--revision",
            "r1",
            "--include-watch-state",
        ])
        .is_err());

        assert!(TestCli::try_parse_from([
            "ext",
            "scan",
            "--provider",
            "jellyfin",
            "--server",
            "srv1",
            "--library",
            "lib1",
            "--viewer",
            "usr1",
            "--origin",
            "https://media.example.com",
            "--token-stdin",
            "--session-count",
        ])
        .is_err());
    }
}
