pub mod cutover;
pub mod discover;
pub mod dispatcharr;
pub mod harvesters;
pub mod parity;
pub mod plan;
pub mod topology;
pub mod types;

pub use cutover::build_cutover_patch;
pub use discover::{discover_raw_stack, infer_app_kind, parse_compose_file, parse_unraid_template};
pub use dispatcharr::{
    apply_dispatcharr_import, diff_dispatcharr_import, harvest_dispatcharr_api,
    new_dispatcharr_discovered_app, rollback_dispatcharr_import, DispatcharrCredentials,
    DispatcharrImportDiff, DispatcharrImportOutcome, DispatcharrRollbackOutcome,
};
pub use harvesters::{harvest_all_apps, is_strict_whitelist_domain, open_sqlite_snapshot};
pub use parity::{collect_unresolved_secrets, compute_parity_scorecard};
pub use plan::{
    build_artifacts, build_proxy_snippets, build_runbooks, build_transition_plan, module_config_key,
};
pub use topology::{analyze_topology, translate_container_path};
pub use types::*;

use chrono::Utc;

pub struct DiscoveryBundle {
    pub report: DiscoveryReport,
    pub secrets: Vec<HarvestedSecretEntry>,
}

/// Run multi-source read-only discovery + config/SQLite snapshot harvesting.
/// Returns a strictly secret-free `DiscoveryReport` alongside in-memory `HarvestedSecretEntry` items
/// for immediate sealing into `SecretVault`.
pub async fn discover_and_harvest(req: &DiscoverRequest) -> DiscoveryBundle {
    let mut raw = discover_raw_stack(req).await;
    let harvest = harvest_all_apps(&mut raw.apps);

    let mut warnings = raw.warnings;
    warnings.extend(harvest.warnings);

    let secrets_sealed_count = harvest.secrets.len();
    let mut report = DiscoveryReport {
        discovered_at: Utc::now(),
        docker_available: raw.docker_available,
        docker_error: raw.docker_error,
        apps: raw.apps,
        ecosystem: harvest.ecosystem,
        secrets_sealed_count,
        unresolved_secrets: Vec::new(),
        warnings,
    };

    let sealed_keys: Vec<String> = harvest
        .secrets
        .iter()
        .map(|s| s.vault_key.clone())
        .collect();
    report.unresolved_secrets = collect_unresolved_secrets(&report, &sealed_keys);

    DiscoveryBundle {
        report,
        secrets: harvest.secrets,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;
    use std::collections::BTreeSet;
    use std::path::{Path, PathBuf};
    use tempfile::tempdir;

    fn create_servarr_fixture(
        root: &Path,
        dir_name: &str,
        db_name: &str,
        instance: &str,
        port: u16,
        api_key: &str,
        is_sonarr: bool,
    ) -> PathBuf {
        let dir = root.join(dir_name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("config.xml"),
            format!(
                "<Config><Port>{port}</Port><ApiKey>{api_key}</ApiKey><InstanceName>{instance}</InstanceName><UrlBase>/{dir_name}</UrlBase></Config>"
            ),
        )
        .unwrap();

        let db_path = dir.join(db_name);
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE RootFolders (Id INTEGER PRIMARY KEY, Path TEXT);
             CREATE TABLE RemotePathMappings (Id INTEGER PRIMARY KEY, Host TEXT, RemotePath TEXT, LocalPath TEXT);
             CREATE TABLE QualityProfiles (Id INTEGER PRIMARY KEY, Name TEXT);
             CREATE TABLE CustomFormats (Id INTEGER PRIMARY KEY, Name TEXT);
             CREATE TABLE Indexers (Id INTEGER PRIMARY KEY, Name TEXT, Implementation TEXT, Settings TEXT, Enable INTEGER, Priority INTEGER);
             CREATE TABLE DownloadClients (Id INTEGER PRIMARY KEY, Name TEXT, Implementation TEXT, Settings TEXT, Enable INTEGER);
             CREATE TABLE Notifications (Id INTEGER PRIMARY KEY, Name TEXT, Implementation TEXT, Settings TEXT);",
        )
        .unwrap();
        if is_sonarr {
            conn.execute_batch(
                "CREATE TABLE Series (Id INTEGER PRIMARY KEY, Title TEXT);
                 INSERT INTO Series VALUES (1, 'Severance'), (2, 'Andor');",
            )
            .unwrap();
            let tv_dir = root.join("media/tv");
            std::fs::create_dir_all(&tv_dir).unwrap();
            conn.execute(
                "INSERT INTO RootFolders (Path) VALUES (?1)",
                [tv_dir.to_string_lossy().as_ref()],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO DownloadClients (Name, Implementation, Settings, Enable) VALUES (?1, ?2, ?3, 1)",
                [
                    "qBit",
                    "QBittorrent",
                    r#"{"host":"127.0.0.1","port":8080,"username":"admin","password":"super_secret_qb_pw","tvCategory":"tv-sonarr"}"#,
                ],
            )
            .unwrap();
        } else {
            // Prowlarr indexers
            conn.execute(
                "INSERT INTO Indexers (Name, Implementation, Settings, Enable, Priority) VALUES (?1, ?2, ?3, 1, 10)",
                [
                    "BTN",
                    "BroadcastheNet",
                    r#"{"baseUrl":"https://api.broadcasthe.net/","apiKey":"super_secret_btn_key","categories":[5000]}"#,
                ],
            )
            .unwrap();
        }
        conn.execute("INSERT INTO QualityProfiles VALUES (1, 'HD-1080p')", [])
            .unwrap();
        db_path
    }

    #[tokio::test]
    async fn full_22_app_stack_discovery_harvest_topology_plan_and_zero_secret_leak() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();

        let sonarr_db = create_servarr_fixture(
            root,
            "sonarr",
            "sonarr.db",
            "Sonarr",
            8989,
            "super_secret_sonarr_api",
            true,
        );
        let sonarr_db_mtime_before = std::fs::metadata(&sonarr_db).unwrap().modified().unwrap();

        create_servarr_fixture(
            root,
            "prowlarr",
            "prowlarr.db",
            "Prowlarr",
            9696,
            "super_secret_prowlarr_api",
            false,
        );

        // qBittorrent
        let qb_dir = root.join("qbittorrent/qBittorrent");
        std::fs::create_dir_all(qb_dir.join("BT_backup")).unwrap();
        let dl_dir = root.join("media/downloads");
        std::fs::create_dir_all(&dl_dir).unwrap();
        std::fs::write(
            qb_dir.join("qBittorrent.conf"),
            format!(
                "[Preferences]\nWebUI\\Port=8080\nWebUI\\Username=admin\nDownloads\\SavePath={}\n",
                dl_dir.display()
            ),
        )
        .unwrap();
        std::fs::write(qb_dir.join("BT_backup/abc.torrent"), b"d8:announce0:e").unwrap();

        // SABnzbd
        let sab_dir = root.join("sabnzbd");
        std::fs::create_dir_all(&sab_dir).unwrap();
        std::fs::write(
            sab_dir.join("sabnzbd.ini"),
            format!(
                "[misc]\nport = 8081\napi_key = super_secret_sab_key\ncomplete_dir = {}\n[servers]\n[[news.example.com]]\nhost = news.example.com\nport = 563\nssl = 1\nusername = nzbuser\npassword = super_secret_nntp_pw\nconnections = 20\nenable = 1\n",
                dl_dir.display()
            ),
        )
        .unwrap();

        // Plex
        let plex_dir = root.join("plex");
        std::fs::create_dir_all(&plex_dir).unwrap();
        std::fs::write(
            plex_dir.join("Preferences.xml"),
            r#"<Preferences FriendlyName="HomePlex" PlexOnlineToken="super_secret_plex_tok" ManualPortMappingPort="32400"/>"#,
        )
        .unwrap();

        // autobrr
        let ab_dir = root.join("autobrr");
        std::fs::create_dir_all(&ab_dir).unwrap();
        std::fs::write(ab_dir.join("config.toml"), "port = 7474\n").unwrap();
        {
            let conn = Connection::open(ab_dir.join("autobrr.db")).unwrap();
            conn.execute_batch(
                "CREATE TABLE irc_network (id INTEGER PRIMARY KEY, name TEXT, server TEXT, port INTEGER, tls INTEGER, nick TEXT, pass TEXT, enabled INTEGER);
                 CREATE TABLE irc_channel (id INTEGER PRIMARY KEY, network_id INTEGER, name TEXT, enabled INTEGER);
                 INSERT INTO irc_network VALUES (1, 'BTN', 'irc.broadcasthe.net', 6697, 1, 'monarr_bot', 'super_secret_irc_pw', 1);
                 INSERT INTO irc_channel VALUES (1, 1, '#BTN-Announce', 1);",
            )
            .unwrap();
        }

        // cross-seed (static parser check; must never execute)
        let cs_dir = root.join("cross-seed");
        std::fs::create_dir_all(&cs_dir).unwrap();
        std::fs::create_dir_all(root.join("media/cross")).unwrap();
        std::fs::write(
            cs_dir.join("config.js"),
            format!(
                "module.exports = {{ apiKey: \"super_secret_cs_key\", linkDirs: [\"{}\"], dataDirs: [\"{}\"], outputDir: \"{}\" }};",
                root.join("media/cross").display(),
                dl_dir.display(),
                root.join("media/torrents").display(),
            ),
        )
        .unwrap();

        // Maintainerr
        let mt_dir = root.join("maintainerr");
        std::fs::create_dir_all(&mt_dir).unwrap();
        {
            let conn = Connection::open(mt_dir.join("maintainerr.sqlite")).unwrap();
            conn.execute_batch(
                "CREATE TABLE settings (id INTEGER PRIMARY KEY, apikey TEXT);
                 CREATE TABLE rule_group (id INTEGER PRIMARY KEY, name TEXT, isActive INTEGER);
                 INSERT INTO settings VALUES (1, 'super_secret_maintainerr_key');
                 INSERT INTO rule_group VALUES (1, 'Prune Old Movies', 1);",
            )
            .unwrap();
        }

        // Compose + .env + Unraid XML
        std::fs::write(
            root.join(".env"),
            format!("MEDIA_ROOT={}\n", root.join("media").display()),
        )
        .unwrap();
        let compose = root.join("docker-compose.yml");
        std::fs::write(
            &compose,
            format!(
                "services:\n  radarr:\n    image: lscr.io/linuxserver/radarr:latest\n    container_name: radarr\n    ports:\n      - \"7878:7878\"\n    volumes:\n      - {}:/config\n      - ${{MEDIA_ROOT}}:/data\n",
                root.join("radarr_cfg").display()
            ),
        )
        .unwrap();
        std::fs::create_dir_all(root.join("radarr_cfg")).unwrap();
        std::fs::write(
            root.join("radarr_cfg/config.xml"),
            "<Config><Port>7878</Port><ApiKey>super_secret_radarr_api</ApiKey></Config>",
        )
        .unwrap();
        std::fs::write(
            root.join("my-tautulli.xml"),
            "<Container><Name>Tautulli</Name><Repository>lscr.io/linuxserver/tautulli</Repository><Config Type=\"Port\" Target=\"8181\">8181</Config></Container>",
        )
        .unwrap();

        let req = DiscoverRequest {
            search_roots: vec![root.to_path_buf()],
            compose_files: vec![compose],
            docker_socket: None,
            docker_host: None,
            probe_localhost: false,
            use_default_paths: false,
            remote_apps: Vec::new(),
        };

        let bundle = discover_and_harvest(&req).await;
        let kinds: BTreeSet<UpstreamAppKind> = bundle.report.apps.iter().map(|a| a.kind).collect();
        assert!(kinds.contains(&UpstreamAppKind::Sonarr));
        assert!(kinds.contains(&UpstreamAppKind::Radarr));
        assert!(kinds.contains(&UpstreamAppKind::Prowlarr));
        assert!(kinds.contains(&UpstreamAppKind::Qbittorrent));
        assert!(kinds.contains(&UpstreamAppKind::Sabnzbd));
        assert!(kinds.contains(&UpstreamAppKind::Plex));
        assert!(kinds.contains(&UpstreamAppKind::Autobrr));
        assert!(kinds.contains(&UpstreamAppKind::CrossSeed));
        assert!(kinds.contains(&UpstreamAppKind::Maintainerr));
        assert!(kinds.contains(&UpstreamAppKind::Tautulli));

        // Ensure source DB was never mutated or left with -shm
        let sonarr_db_mtime_after = std::fs::metadata(&sonarr_db).unwrap().modified().unwrap();
        assert_eq!(sonarr_db_mtime_before, sonarr_db_mtime_after);
        assert!(!root.join("sonarr/sonarr.db-shm").exists());

        // Ensure secrets were extracted into HarvestedSecretEntry and NEVER appear in report/plan/toml
        assert!(bundle.secrets.len() >= 8);
        assert!(bundle
            .secrets
            .iter()
            .any(|s| s.vault_key == "clients.qbittorrent.password"
                && s.value.expose_secret() == "super_secret_qb_pw"));

        let topology = analyze_topology(&bundle.report);
        assert!(topology
            .hardlink_checks
            .iter()
            .any(|h| h.domain == "tv" && h.status == HardlinkStatus::VerifiedSameFs));
        assert!(topology
            .whitelist_checks
            .iter()
            .any(|w| w.domain == "api.broadcasthe.net" && w.strict_whitelist));

        let plan = build_transition_plan(&bundle.report, &topology);
        assert!(plan.recommended_modules.contains(&ModuleId::MediaTv));
        assert!(plan.recommended_modules.contains(&ModuleId::MediaMovies));
        assert!(plan.recommended_modules.contains(&ModuleId::Racer));
        assert!(plan.recommended_modules.contains(&ModuleId::Retention));

        // Verify zero-secret-leak across all serializable outputs!
        let serialized = format!(
            "{}\n{}\n{}",
            serde_json::to_string(&bundle.report).unwrap(),
            serde_json::to_string(&plan).unwrap(),
            plan.artifacts.monarr_toml
        );
        for leaked in [
            "super_secret_sonarr_api",
            "super_secret_prowlarr_api",
            "super_secret_qb_pw",
            "super_secret_btn_key",
            "super_secret_sab_key",
            "super_secret_nntp_pw",
            "super_secret_plex_tok",
            "super_secret_irc_pw",
            "super_secret_cs_key",
            "super_secret_maintainerr_key",
            "super_secret_radarr_api",
        ] {
            assert!(
                !serialized.contains(leaked),
                "secret '{leaked}' must never be serialized"
            );
        }

        // Parity + progressive cutover verification
        let live = MonarrLiveSnapshot {
            catalog_items: 2,
            tv_items: 2,
            movie_items: 0,
            quality_profiles: 2,
            custom_formats: 0,
            indexers_total: 1,
            native_indexers: 1,
            transfers_total: 0,
            qbit_reachable: true,
            plex_connected: true,
            sealed_vault_keys: bundle.secrets.iter().map(|s| s.vault_key.clone()).collect(),
            tracker_routes: [(
                "api.broadcasthe.net".to_string(),
                monarr_core::TransferBackendKind::Qbittorrent,
            )]
            .into_iter()
            .collect(),
        };
        let scorecard = compute_parity_scorecard(&bundle.report, &topology, &live);
        assert_eq!(scorecard.readiness, CutoverReadiness::Ready);
        assert_eq!(scorecard.overall_score, 100);

        let cut = build_cutover_patch(
            &bundle.report,
            &CutoverRequest {
                domains: vec![CutoverDomain::Tv],
                enable_compat_shims: true,
                migrate_non_whitelist_transfers: false,
                dry_run: true,
            },
        );
        assert_eq!(cut.stop_commands.len(), 1);
        assert_eq!(cut.stop_commands[0].kind, UpstreamAppKind::Sonarr);
        assert_eq!(cut.config_patch["media"]["tv_automation_dry_run"], false);
        assert_eq!(cut.config_patch["web"]["enable_sonarr_compat"], true);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn docker_unix_socket_discovery_parses_containers_and_mounts() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::UnixListener;

        let tmp = tempdir().unwrap();
        let sock_path = tmp.path().join("docker.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();

        tokio::spawn(async move {
            for _ in 0..2 {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 2048];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req_str = String::from_utf8_lossy(&buf[..n]);
                let body = if req_str.contains("/containers/json") {
                    r#"[{"Id":"abc123def456","Names":["/sonarr"],"Image":"lscr.io/linuxserver/sonarr:latest","State":"running","Ports":[{"PrivatePort":8989,"PublicPort":8989}],"Mounts":[{"Source":"/host/sonarr","Destination":"/config","RW":true}]}]"#
                } else {
                    r#"{"Id":"abc123def456","Name":"/sonarr","Config":{"Image":"lscr.io/linuxserver/sonarr:latest","Env":["URL_BASE=/tv","TZ=UTC"]},"State":{"Running":true},"Mounts":[{"Source":"/host/sonarr","Destination":"/config","RW":true},{"Source":"/data/media","Destination":"/data","RW":true}]}"#
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            }
        });

        let req = DiscoverRequest {
            search_roots: Vec::new(),
            compose_files: Vec::new(),
            docker_socket: Some(sock_path),
            docker_host: None,
            probe_localhost: false,
            use_default_paths: false,
            remote_apps: Vec::new(),
        };
        let bundle = discover_and_harvest(&req).await;
        assert!(bundle.report.docker_available);
        assert_eq!(bundle.report.apps.len(), 1);
        let s = &bundle.report.apps[0];
        assert_eq!(s.kind, UpstreamAppKind::Sonarr);
        assert_eq!(s.port, Some(8989));
        assert_eq!(s.url_base.as_deref(), Some("/tv"));
        assert_eq!(s.mounts.len(), 2);
    }
}
