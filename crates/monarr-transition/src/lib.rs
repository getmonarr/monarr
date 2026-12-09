pub mod cutover;
pub mod discover;
pub mod dispatcharr;
pub mod harvesters;
pub mod parity;
pub mod plan;
pub mod topology;
pub mod types;

pub use cutover::{build_cutover_patch, build_cutover_patch_with_options};
pub use discover::{
    discover_raw_stack, infer_app_kind, is_running_in_container, parse_compose_file,
    parse_unraid_template,
};
pub use dispatcharr::{
    apply_dispatcharr_import, diff_dispatcharr_import, harvest_dispatcharr_api,
    new_dispatcharr_discovered_app, rollback_dispatcharr_import, DispatcharrCredentials,
    DispatcharrImportDiff, DispatcharrImportOutcome, DispatcharrRollbackOutcome,
};
pub use harvesters::{
    harvest_all_apps, is_strict_whitelist_domain, open_sqlite_snapshot, scrub_url_secrets,
};
pub use parity::{collect_unresolved_secrets, compute_parity_scorecard};
pub use plan::{
    build_artifacts, build_artifacts_with_options, build_proxy_snippets,
    build_proxy_snippets_for_target, build_runbooks, build_transition_plan,
    build_transition_plan_with_options, module_config_key, preferred_default_backend,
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
    let raw = discover_raw_stack(req).await;
    let mut warnings = raw.warnings;
    let mut apps = raw.apps;
    let harvest = match tokio::task::spawn_blocking(move || {
        let out = harvest_all_apps(&mut apps);
        (apps, out)
    })
    .await
    {
        Ok((harvested_apps, out)) => {
            apps = harvested_apps;
            out
        }
        Err(e) => {
            apps = Vec::new();
            let mut out = harvesters::HarvestOutput::default();
            out.warnings.push(format!("harvest worker panicked: {e}"));
            out
        }
    };

    warnings.extend(harvest.warnings);

    let secrets_sealed_count = harvest.secrets.len();
    let mut report = DiscoveryReport {
        discovered_at: Utc::now(),
        docker_available: raw.docker_available,
        docker_error: raw.docker_error,
        apps,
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
    use std::collections::{BTreeMap, BTreeSet};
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
            .any(|w| w.domain == "broadcasthe.net" && w.strict_whitelist));
        assert!(topology
            .whitelist_checks
            .iter()
            .any(|w| w.domain == "landof.tv" && w.strict_whitelist));

        let plan = build_transition_plan(&bundle.report, &topology);
        assert!(plan.recommended_modules.contains(&ModuleId::MediaTv));
        assert!(plan.recommended_modules.contains(&ModuleId::MediaMovies));
        assert!(plan.recommended_modules.contains(&ModuleId::Racer));
        assert!(plan.recommended_modules.contains(&ModuleId::Retention));
        assert_eq!(
            plan.shadow_config_patch["clients"]["tracker_routes"]["broadcasthe.net"],
            "qbittorrent"
        );
        assert_eq!(
            plan.shadow_config_patch["clients"]["tracker_routes"]["landof.tv"],
            "qbittorrent"
        );
        let parsed_toml: monarr_core::MonarrConfig =
            toml::from_str(&plan.artifacts.monarr_toml).expect("valid generated monarr.toml");
        assert_eq!(parsed_toml.web.bind_addr, "0.0.0.0:8787");
        assert_eq!(parsed_toml.general.data_dir, PathBuf::from("/config"));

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
            tracker_routes: [
                (
                    "broadcasthe.net".to_string(),
                    monarr_core::TransferBackendKind::Qbittorrent,
                ),
                (
                    "landof.tv".to_string(),
                    monarr_core::TransferBackendKind::Qbittorrent,
                ),
            ]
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

    #[tokio::test]
    async fn sonarr_v4_radarr_v5_prowlarr_apps_profiles_and_cardigann_extra_field_data() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();

        // Sonarr v4: Indexers table uses EnableRss/EnableAutomaticSearch/EnableInteractiveSearch (NO Enable column!)
        let sonarr_dir = root.join("sonarr");
        std::fs::create_dir_all(&sonarr_dir).unwrap();
        std::fs::write(
            sonarr_dir.join("config.xml"),
            "<Config><Port>8989</Port><ApiKey>sonarr_v4_secret</ApiKey><InstanceName>Sonarr</InstanceName></Config>",
        )
        .unwrap();
        {
            let conn = Connection::open(sonarr_dir.join("sonarr.db")).unwrap();
            conn.execute_batch(
                "CREATE TABLE RootFolders (Id INTEGER PRIMARY KEY, Path TEXT);
                 CREATE TABLE RemotePathMappings (Id INTEGER PRIMARY KEY, Host TEXT, RemotePath TEXT, LocalPath TEXT);
                 CREATE TABLE QualityProfiles (Id INTEGER PRIMARY KEY, Name TEXT);
                 CREATE TABLE CustomFormats (Id INTEGER PRIMARY KEY, Name TEXT);
                 CREATE TABLE Series (Id INTEGER PRIMARY KEY, Title TEXT);
                 CREATE TABLE Indexers (Id INTEGER PRIMARY KEY, Name TEXT, Implementation TEXT, Settings TEXT, EnableRss INTEGER, EnableAutomaticSearch INTEGER, EnableInteractiveSearch INTEGER, Priority INTEGER);
                 CREATE TABLE DownloadClients (Id INTEGER PRIMARY KEY, Name TEXT, Implementation TEXT, Settings TEXT, Enable INTEGER);
                 CREATE TABLE Notifications (Id INTEGER PRIMARY KEY, Name TEXT, Implementation TEXT, Settings TEXT);
                 INSERT INTO Indexers VALUES (1, 'MyVeryLongTrackerNameForTestingVaultKeyLengthCapExceedingNinetySixCharactersWhenCombinedWithPrefixAndId', 'Torznab', '{\"baseUrl\":\"https://user:embedded_pw@tracker.example.com/api?apikey=url_api_secret&sort=seeders\",\"apiKey\":\"sonarr_v4_idx_secret\"}', 0, 1, 0, 15);
                 INSERT INTO Indexers VALUES (2, 'DisabledTracker', 'Torznab', '{\"baseUrl\":\"https://disabled.example.com\",\"apiKey\":\"disabled_key\"}', 0, 0, 0, 25);",
            )
            .unwrap();
        }

        // Radarr v5 without config.xml API key -> cross-enriched from Prowlarr Applications!
        let radarr_dir = root.join("radarr");
        std::fs::create_dir_all(&radarr_dir).unwrap();
        std::fs::write(
            radarr_dir.join("config.xml"),
            "<Config><Port>7878</Port><InstanceName>Radarr</InstanceName></Config>",
        )
        .unwrap();
        Connection::open(radarr_dir.join("radarr.db"))
            .unwrap()
            .execute_batch(
                "CREATE TABLE RootFolders (Id INTEGER PRIMARY KEY, Path TEXT);
                 CREATE TABLE QualityProfiles (Id INTEGER PRIMARY KEY, Name TEXT);
                 CREATE TABLE CustomFormats (Id INTEGER PRIMARY KEY, Name TEXT);
                 CREATE TABLE Movies (Id INTEGER PRIMARY KEY, Title TEXT);
                 CREATE TABLE Indexers (Id INTEGER PRIMARY KEY, Name TEXT, Implementation TEXT, Settings TEXT, EnableRss INTEGER, EnableAutomaticSearch INTEGER, EnableInteractiveSearch INTEGER);
                 INSERT INTO Indexers VALUES (1, 'PTP', 'PassThePopcorn', '{\"baseUrl\":\"https://passthepopcorn.me\",\"apiUser\":\"ptp_user_secret\",\"apiKey\":\"ptp_key_secret\"}', 1, 1, 1);",
            )
            .unwrap();

        // Prowlarr with AppProfiles, Applications, and Cardigann extraFieldData + custom YAML
        let prowlarr_dir = root.join("prowlarr");
        std::fs::create_dir_all(prowlarr_dir.join("Definitions/Custom")).unwrap();
        std::fs::write(
            prowlarr_dir.join("config.xml"),
            "<Config><Port>9696</Port><ApiKey>prowlarr_secret</ApiKey><InstanceName>Prowlarr</InstanceName></Config>",
        )
        .unwrap();
        std::fs::write(
            prowlarr_dir.join("Definitions/Custom/customsite.yml"),
            "id: customsite\nname: CustomSite\ntype: private\n",
        )
        .unwrap();
        {
            let conn = Connection::open(prowlarr_dir.join("prowlarr.db")).unwrap();
            conn.execute_batch(
                "CREATE TABLE AppProfiles (Id INTEGER PRIMARY KEY, Name TEXT, EnableRss INTEGER, EnableAutomaticSearch INTEGER, EnableInteractiveSearch INTEGER, MinimumSeeders INTEGER);
                 CREATE TABLE Applications (Id INTEGER PRIMARY KEY, Name TEXT, Implementation TEXT, Settings TEXT, SyncLevel TEXT);
                 CREATE TABLE QualityProfiles (Id INTEGER PRIMARY KEY, Name TEXT);
                 CREATE TABLE CustomFormats (Id INTEGER PRIMARY KEY, Name TEXT);
                 CREATE TABLE Indexers (Id INTEGER PRIMARY KEY, Name TEXT, Implementation TEXT, Settings TEXT, Enable INTEGER, Priority INTEGER, AppProfileId INTEGER);
                 INSERT INTO AppProfiles VALUES (1, 'Standard', 1, 1, 1, 2);
                 INSERT INTO Applications VALUES (1, 'Radarr', 'Radarr', '{\"baseUrl\":\"http://127.0.0.1:7878\",\"apiKey\":\"radarr_cross_secret\"}', 'fullSync');
                 INSERT INTO Indexers VALUES (1, 'CustomAvz', 'Cardigann', '{\"definitionFile\":\"customsite\",\"baseUrl\":\"https://avistaz.to\",\"extraFieldData\":{\"username\":\"avz_u\",\"password\":\"avz_p\",\"pid\":\"avz_pid_secret\",\"freeleech\":true,\"sort\":\"created\"}}', 1, 20, 1);
                 INSERT INTO Indexers VALUES (2, 'BTNLand', 'Cardigann', '{\"baseUrl\":\"https://landof.tv/api\",\"extraFieldData\":[{\"name\":\"apikey\",\"value\":\"btn_land_secret\"}]}', 1, 10, 1);",
            )
            .unwrap();
        }

        let req = DiscoverRequest {
            search_roots: vec![root.to_path_buf()],
            compose_files: Vec::new(),
            docker_socket: None,
            docker_host: None,
            probe_localhost: false,
            use_default_paths: false,
            remote_apps: Vec::new(),
        };
        let bundle = discover_and_harvest(&req).await;

        // Every harvested vault key must pass validate_secret_key (<= 96 chars)
        for sec in &bundle.secrets {
            assert!(
                monarr_core::validate_secret_key(&sec.vault_key).is_ok(),
                "invalid/oversized vault key: {}",
                sec.vault_key
            );
        }

        // Sonarr v4 indexers harvested (1 enabled via EnableAutomaticSearch, 1 disabled)
        let long_idx = bundle
            .report
            .ecosystem
            .indexers
            .iter()
            .find(|i| i.name.starts_with("MyVeryLongTracker"))
            .expect("Sonarr v4 indexer harvested");
        assert!(long_idx.enabled);
        assert_eq!(long_idx.url, "https://tracker.example.com/api?sort=seeders");
        assert!(!long_idx.url.contains("embedded_pw"));
        assert!(!long_idx.url.contains("url_api_secret"));

        // Radarr cross-enriched from Prowlarr Applications
        assert!(bundle
            .secrets
            .iter()
            .any(|s| s.vault_key == "arr_sync.radarr.api_key"
                && s.value.expose_secret() == "radarr_cross_secret"));

        // Prowlarr metadata captured AppProfiles & Applications cleanly
        let prowlarr = bundle
            .report
            .apps
            .iter()
            .find(|a| a.kind == UpstreamAppKind::Prowlarr)
            .unwrap();
        assert_eq!(prowlarr.metadata["prowlarr_app_profiles_count"], 1);
        assert_eq!(prowlarr.metadata["prowlarr_applications_count"], 1);

        // Cardigann extraFieldData mapped secrets to Vault slots and non-secrets to extra_params
        let custom_avz = bundle
            .report
            .ecosystem
            .indexers
            .iter()
            .find(|i| i.name == "CustomAvz")
            .unwrap();
        assert_eq!(
            custom_avz.extra_params.get("freeleech").map(String::as_str),
            Some("true")
        );
        assert_eq!(
            custom_avz.extra_params.get("sort").map(String::as_str),
            Some("created")
        );
        assert!(custom_avz.extra_params.contains_key("cardigann_yaml"));
        assert!(!custom_avz.extra_params.contains_key("password"));
        assert!(!custom_avz.extra_params.contains_key("pid"));
        assert!(custom_avz.api_user_slot.is_some());
        assert!(custom_avz.passkey_slot.is_some());
        assert!(custom_avz.api_key_slot.is_some());

        // landof.tv detected as BTN strict-whitelist
        let btn_land = bundle
            .report
            .ecosystem
            .indexers
            .iter()
            .find(|i| i.name == "BTNLand")
            .unwrap();
        assert!(btn_land.strict_whitelist);
        assert_eq!(btn_land.kind, "btn_json_rpc");

        let serialized = serde_json::to_string(&bundle.report).unwrap();
        for secret in [
            "sonarr_v4_secret",
            "embedded_pw",
            "url_api_secret",
            "sonarr_v4_idx_secret",
            "radarr_cross_secret",
            "avz_p",
            "avz_pid_secret",
            "btn_land_secret",
            "ptp_key_secret",
        ] {
            assert!(!serialized.contains(secret), "leaked secret {secret}");
        }
    }

    #[tokio::test]
    async fn autobrr_irc_sasl_nickserv_and_deterministic_multi_instance_slots() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();

        let ab_dir = root.join("autobrr");
        std::fs::create_dir_all(&ab_dir).unwrap();
        std::fs::write(ab_dir.join("config.toml"), "port = 7474\n").unwrap();
        {
            let conn = Connection::open(ab_dir.join("autobrr.db")).unwrap();
            conn.execute_batch(
                "CREATE TABLE irc_network (id INTEGER PRIMARY KEY, name TEXT, server TEXT, port INTEGER, tls INTEGER, nick TEXT, pass TEXT, auth_mechanism TEXT, auth_account TEXT, auth_password TEXT, enabled INTEGER);
                 CREATE TABLE irc_channel (id INTEGER PRIMARY KEY, network_id INTEGER, name TEXT, enabled INTEGER);
                 INSERT INTO irc_network VALUES (1, 'PTP', 'irc.passthepopcorn.me', 6697, 1, 'monarr_ptp', 'srv_pass_ignored_or_ns', 'SASL_PLAIN', 'sasl_user_1', 'super_secret_sasl_pw', 1);
                 INSERT INTO irc_network VALUES (2, 'RED', 'irc.scratch-network.net', 6697, 1, 'monarr_red', '', 'NICKSERV', '', 'super_secret_nickserv_pw', 1);
                 INSERT INTO irc_channel VALUES (1, 1, '#ptp-announce', 1), (2, 2, '#red-announced', 1);",
            )
            .unwrap();
        }

        // Distinct instances: sonarr + sonarr-4k, kapowarr-2, maintainerr-2, tautulli-2
        create_servarr_fixture(
            root,
            "sonarr",
            "sonarr.db",
            "Sonarr",
            8989,
            "key_sonarr_1080",
            true,
        );
        create_servarr_fixture(
            root,
            "sonarr-4k",
            "sonarr.db",
            "Sonarr 4K",
            8990,
            "key_sonarr_4k",
            true,
        );

        let kp_dir = root.join("kapowarr-2");
        std::fs::create_dir_all(&kp_dir).unwrap();
        Connection::open(kp_dir.join("Kapowarr.db"))
            .unwrap()
            .execute_batch(
                "CREATE TABLE config (key TEXT PRIMARY KEY, value TEXT);
                 CREATE TABLE root_folders (id INTEGER PRIMARY KEY, folder TEXT);
                 INSERT INTO config VALUES ('api_key', 'kp2_secret');",
            )
            .unwrap();

        let mt_dir = root.join("maintainerr-2");
        std::fs::create_dir_all(&mt_dir).unwrap();
        Connection::open(mt_dir.join("maintainerr.sqlite"))
            .unwrap()
            .execute_batch(
                "CREATE TABLE settings (id INTEGER PRIMARY KEY, apikey TEXT);
                 CREATE TABLE rule_group (id INTEGER PRIMARY KEY, name TEXT, isActive INTEGER);
                 INSERT INTO settings VALUES (1, 'mt2_secret');",
            )
            .unwrap();

        let tt_dir = root.join("tautulli-2");
        std::fs::create_dir_all(&tt_dir).unwrap();
        std::fs::write(
            tt_dir.join("config.ini"),
            "api_key = tt2_secret\nhttp_port = 8182\n",
        )
        .unwrap();

        let req = DiscoverRequest {
            search_roots: vec![root.to_path_buf()],
            compose_files: Vec::new(),
            docker_socket: None,
            docker_host: None,
            probe_localhost: false,
            use_default_paths: false,
            remote_apps: Vec::new(),
        };
        let bundle = discover_and_harvest(&req).await;

        let sonarr_instances: Vec<&DiscoveredApp> = bundle
            .report
            .apps
            .iter()
            .filter(|a| a.kind == UpstreamAppKind::Sonarr)
            .collect();
        assert_eq!(sonarr_instances.len(), 2);
        assert!(sonarr_instances
            .iter()
            .any(|a| a.id == "sonarr" && a.port == Some(8989)));
        assert!(sonarr_instances
            .iter()
            .any(|a| a.id == "sonarr-4k" && a.port == Some(8990)));

        assert!(bundle
            .secrets
            .iter()
            .any(|s| s.vault_key == "arr_sync.kapowarr-2.api_key"
                && s.value.expose_secret() == "kp2_secret"));
        assert!(bundle
            .secrets
            .iter()
            .any(|s| s.vault_key == "arr_sync.maintainerr-2.api_key"
                && s.value.expose_secret() == "mt2_secret"));
        assert!(bundle
            .secrets
            .iter()
            .any(|s| s.vault_key == "arr_sync.tautulli-2.api_key"
                && s.value.expose_secret() == "tt2_secret"));

        let ptp_irc = bundle
            .report
            .ecosystem
            .irc_networks
            .iter()
            .find(|n| n.name == "PTP")
            .unwrap();
        assert_eq!(ptp_irc.sasl_username.as_deref(), Some("sasl_user_1"));
        assert_eq!(
            ptp_irc.sasl_password_slot.as_deref(),
            Some("racer.ptp.sasl_password")
        );
        assert!(bundle
            .secrets
            .iter()
            .any(|s| s.vault_key == "racer.ptp.sasl_password"
                && s.value.expose_secret() == "super_secret_sasl_pw"));

        let red_irc = bundle
            .report
            .ecosystem
            .irc_networks
            .iter()
            .find(|n| n.name == "RED")
            .unwrap();
        assert_eq!(
            red_irc.nickserv_password_slot.as_deref(),
            Some("racer.red.nickserv_password")
        );
        assert!(bundle
            .secrets
            .iter()
            .any(|s| s.vault_key == "racer.red.nickserv_password"
                && s.value.expose_secret() == "super_secret_nickserv_pw"));
    }

    #[test]
    fn remote_path_mapping_longest_prefix_and_host_scoping() {
        let tmp = tempdir().unwrap();
        let host_complete = tmp.path().join("data/complete");
        let host_dl = tmp.path().join("data/downloads");
        let host_tv = tmp.path().join("data/tv");
        std::fs::create_dir_all(&host_complete).unwrap();
        std::fs::create_dir_all(&host_dl).unwrap();
        std::fs::create_dir_all(&host_tv).unwrap();

        let rms = vec![
            HarvestedRemotePathMapping {
                source_app_id: "sonarr".into(),
                host: "qbittorrent".into(),
                remote_path: PathBuf::from("/downloads"),
                local_path: PathBuf::from("/data/downloads"),
            },
            HarvestedRemotePathMapping {
                source_app_id: "sonarr".into(),
                host: "qbittorrent".into(),
                remote_path: PathBuf::from("/downloads/complete"),
                local_path: PathBuf::from("/data/complete"),
            },
        ];
        let mounts = vec![MountMapping {
            host_path: tmp.path().join("data"),
            container_path: PathBuf::from("/data"),
            read_only: false,
        }];
        let resolved =
            translate_container_path(Path::new("/downloads/complete/tv/Show"), &mounts, &rms);
        assert_eq!(resolved, host_complete.join("tv/Show"));

        // Ensure analyze_topology does not corrupt root_folders with RemotePathMappings
        let report = DiscoveryReport {
            discovered_at: Utc::now(),
            docker_available: false,
            docker_error: None,
            apps: vec![DiscoveredApp {
                id: "sonarr".into(),
                kind: UpstreamAppKind::Sonarr,
                name: "Sonarr".into(),
                family: AppFamily::CoreArr,
                sources: vec![DiscoverySource::DockerSocket],
                url: Some("http://sonarr:8989".into()),
                candidate_urls: vec!["http://sonarr:8989".into()],
                url_base: None,
                port: Some(8989),
                reachable: true,
                container_id: None,
                container_name: Some("sonarr".into()),
                container_image: None,
                container_running: Some(true),
                compose_file: None,
                compose_service: Some("sonarr".into()),
                unraid_template: None,
                config_dir: None,
                config_file: None,
                db_file: None,
                mounts: vec![
                    MountMapping {
                        host_path: tmp.path().join("data"),
                        container_path: PathBuf::from("/data"),
                        read_only: false,
                    },
                    MountMapping {
                        host_path: host_tv.clone(),
                        container_path: PathBuf::from("/downloads/complete/tv"),
                        read_only: false,
                    },
                ],
                root_folders: vec![PathBuf::from("/data/tv")],
                download_dirs: Vec::new(),
                username: None,
                vault_slots: Vec::new(),
                auth_status: AuthHarvestStatus::NoAuthRequired,
                recommended_modules: vec![ModuleId::MediaTv],
                notes: Vec::new(),
                metadata: BTreeMap::new(),
            }],
            ecosystem: HarvestedEcosystemData {
                remote_path_mappings: vec![HarvestedRemotePathMapping {
                    source_app_id: "sonarr".into(),
                    host: "seedbox-other".into(),
                    remote_path: PathBuf::from("/data/tv"),
                    local_path: PathBuf::from("/wrong/path"),
                }],
                ..Default::default()
            },
            secrets_sealed_count: 0,
            unresolved_secrets: Vec::new(),
            warnings: Vec::new(),
        };
        let topo = analyze_topology(&report);
        assert_eq!(topo.resolved_tv_roots, vec![host_tv]);
    }

    #[test]
    fn crossseed_serde_nas_default_backend_artifacts_and_parity_health() {
        // 1. CutoverDomain::CrossSeed serde roundtrip + aliases
        assert_eq!(
            serde_json::to_string(&CutoverDomain::CrossSeed).unwrap(),
            "\"crossseed\""
        );
        assert_eq!(
            serde_json::from_str::<CutoverDomain>("\"crossseed\"").unwrap(),
            CutoverDomain::CrossSeed
        );
        assert_eq!(
            serde_json::from_str::<CutoverDomain>("\"cross_seed\"").unwrap(),
            CutoverDomain::CrossSeed
        );
        assert_eq!(
            serde_json::from_str::<CutoverDomain>("\"cross-seed\"").unwrap(),
            CutoverDomain::CrossSeed
        );

        // 2. NAS profile chooses Qbittorrent & skips uncompiled modules
        let report = DiscoveryReport {
            discovered_at: Utc::now(),
            docker_available: false,
            docker_error: None,
            apps: vec![
                DiscoveredApp {
                    id: "qbittorrent".into(),
                    kind: UpstreamAppKind::Qbittorrent,
                    name: "qBittorrent".into(),
                    family: AppFamily::DownloadClients,
                    sources: vec![DiscoverySource::LocalFilesystem],
                    url: Some("http://127.0.0.1:8080".into()),
                    candidate_urls: Vec::new(),
                    url_base: None,
                    port: Some(8080),
                    reachable: false,
                    container_id: None,
                    container_name: None,
                    container_image: None,
                    container_running: None,
                    compose_file: None,
                    compose_service: None,
                    unraid_template: None,
                    config_dir: None,
                    config_file: None,
                    db_file: None,
                    mounts: Vec::new(),
                    root_folders: Vec::new(),
                    download_dirs: Vec::new(),
                    username: Some("admin".into()),
                    vault_slots: vec!["clients.qbittorrent.password".into()],
                    auth_status: AuthHarvestStatus::HarvestedFromDb,
                    recommended_modules: UpstreamAppKind::Qbittorrent
                        .recommended_modules()
                        .to_vec(),
                    notes: Vec::new(),
                    metadata: BTreeMap::new(),
                },
                DiscoveredApp {
                    id: "plex".into(),
                    kind: UpstreamAppKind::Plex,
                    name: "Plex".into(),
                    family: AppFamily::MediaAndCompanions,
                    sources: vec![DiscoverySource::LocalFilesystem],
                    url: Some("http://127.0.0.1:32400".into()),
                    candidate_urls: Vec::new(),
                    url_base: None,
                    port: Some(32400),
                    reachable: false,
                    container_id: None,
                    container_name: None,
                    container_image: None,
                    container_running: None,
                    compose_file: None,
                    compose_service: None,
                    unraid_template: None,
                    config_dir: None,
                    config_file: None,
                    db_file: None,
                    mounts: Vec::new(),
                    root_folders: Vec::new(),
                    download_dirs: Vec::new(),
                    username: None,
                    vault_slots: vec!["plex.token".into()],
                    auth_status: AuthHarvestStatus::HarvestedFromConfig,
                    recommended_modules: UpstreamAppKind::Plex.recommended_modules().to_vec(),
                    notes: Vec::new(),
                    metadata: BTreeMap::new(),
                },
                DiscoveredApp {
                    id: "lidarr".into(),
                    kind: UpstreamAppKind::Lidarr,
                    name: "Lidarr".into(),
                    family: AppFamily::CoreArr,
                    sources: vec![DiscoverySource::LocalFilesystem],
                    url: Some("http://127.0.0.1:8686".into()),
                    candidate_urls: Vec::new(),
                    url_base: None,
                    port: Some(8686),
                    reachable: false,
                    container_id: None,
                    container_name: None,
                    container_image: None,
                    container_running: None,
                    compose_file: None,
                    compose_service: None,
                    unraid_template: None,
                    config_dir: None,
                    config_file: None,
                    db_file: None,
                    mounts: Vec::new(),
                    root_folders: Vec::new(),
                    download_dirs: Vec::new(),
                    username: None,
                    vault_slots: vec!["arr_sync.lidarr.api_key".into()],
                    auth_status: AuthHarvestStatus::HarvestedFromConfig,
                    recommended_modules: UpstreamAppKind::Lidarr.recommended_modules().to_vec(),
                    notes: Vec::new(),
                    metadata: BTreeMap::new(),
                },
                DiscoveredApp {
                    id: "jellyfin".into(),
                    kind: UpstreamAppKind::Jellyfin,
                    name: "Jellyfin".into(),
                    family: AppFamily::MediaAndCompanions,
                    sources: vec![DiscoverySource::LocalFilesystem],
                    url: Some("http://127.0.0.1:8096".into()),
                    candidate_urls: Vec::new(),
                    url_base: None,
                    port: Some(8096),
                    reachable: false,
                    container_id: None,
                    container_name: None,
                    container_image: None,
                    container_running: None,
                    compose_file: None,
                    compose_service: None,
                    unraid_template: None,
                    config_dir: None,
                    config_file: None,
                    db_file: None,
                    mounts: Vec::new(),
                    root_folders: Vec::new(),
                    download_dirs: Vec::new(),
                    username: None,
                    vault_slots: Vec::new(),
                    auth_status: AuthHarvestStatus::NoAuthRequired,
                    recommended_modules: UpstreamAppKind::Jellyfin.recommended_modules().to_vec(),
                    notes: Vec::new(),
                    metadata: BTreeMap::new(),
                },
            ],
            ecosystem: HarvestedEcosystemData {
                indexers: vec![HarvestedIndexer {
                    id: "tx-btn".into(),
                    source_app_id: "prowlarr".into(),
                    name: "BTN".into(),
                    implementation: "BroadcastheNet".into(),
                    preset_id: Some("btn".into()),
                    kind: "btn_json_rpc".into(),
                    url: "https://api.broadcasthe.net/".into(),
                    privacy: "private".into(),
                    enabled: true,
                    priority: 10,
                    categories: vec![5000],
                    tracker_domain: Some("broadcasthe.net".into()),
                    strict_whitelist: true,
                    max_queries_per_hour: Some(150),
                    api_key_slot: None,
                    api_user_slot: None,
                    passkey_slot: None,
                    cookie_slot: None,
                    extra_params: BTreeMap::new(),
                }],
                remote_path_mappings: vec![HarvestedRemotePathMapping {
                    source_app_id: "sonarr".into(),
                    host: "127.0.0.1".into(),
                    remote_path: PathBuf::from("/downloads"),
                    local_path: PathBuf::from("/data/downloads"),
                }],
                ..Default::default()
            },
            secrets_sealed_count: 3,
            unresolved_secrets: Vec::new(),
            warnings: Vec::new(),
        };

        let topo = analyze_topology(&report);
        let plan_opts = TransitionPlanOptions {
            compiled_modules: Some(vec![
                ModuleId::Web,
                ModuleId::Mcp,
                ModuleId::Indexers,
                ModuleId::BtExternal,
                ModuleId::Guardian,
                ModuleId::Plex,
            ]),
            bind_addr: None,
            container_mode: None,
        };
        let plan = build_transition_plan_with_options(&report, &topo, &plan_opts);
        assert_eq!(plan.default_backend, Some(TransferBackendKind::Qbittorrent));
        assert_eq!(
            plan.shadow_config_patch["clients"]["default_backend"],
            "qbittorrent"
        );
        assert!(plan.skipped_modules.contains(&ModuleId::MediaServer));
        assert!(!plan.recommended_modules.contains(&ModuleId::MediaServer));
        assert!(plan.artifacts.docker_compose_yml.contains("PUID="));
        assert!(plan.artifacts.docker_compose_yml.contains("PGID="));
        assert!(plan.artifacts.docker_compose_yml.contains("TZ="));
        assert!(plan
            .artifacts
            .docker_compose_yml
            .contains("MONARR_VAULT_KEY_FILE"));
        assert!(plan.artifacts.docker_compose_yml.contains("8787:8787"));
        assert!(plan.artifacts.docker_compose_yml.contains("/healthz"));

        let parsed_cfg: monarr_core::MonarrConfig =
            toml::from_str(&plan.artifacts.monarr_toml).expect("valid NAS monarr.toml");
        assert_eq!(
            parsed_cfg.clients.default_backend,
            TransferBackendKind::Qbittorrent
        );
        let qbit_cfg = parsed_cfg
            .clients
            .qbittorrent
            .as_ref()
            .expect("primary qBit config emitted");
        assert_eq!(qbit_cfg.path_mappings.len(), 1);
        assert_eq!(qbit_cfg.path_mappings[0].remote_prefix, "/downloads");
        assert_eq!(qbit_cfg.path_mappings[0].local_prefix, "/data/downloads");
        assert_eq!(
            parsed_cfg.clients.tracker_routes.get("broadcasthe.net"),
            Some(&TransferBackendKind::Qbittorrent)
        );
        assert_eq!(
            parsed_cfg.clients.tracker_routes.get("landof.tv"),
            Some(&TransferBackendKind::Qbittorrent)
        );

        let cut = build_cutover_patch_with_options(
            &report,
            &CutoverRequest {
                domains: vec![
                    CutoverDomain::Transfers,
                    CutoverDomain::Music,
                    CutoverDomain::Tv,
                ],
                enable_compat_shims: false,
                migrate_non_whitelist_transfers: false,
                dry_run: true,
            },
            &CutoverOptions {
                compiled_modules: plan_opts.compiled_modules.clone(),
            },
        );
        assert_eq!(cut.default_backend, Some(TransferBackendKind::Qbittorrent));
        assert_eq!(
            cut.config_patch["clients"]["default_backend"],
            "qbittorrent"
        );
        assert!(cut.skipped_modules.contains(&ModuleId::MediaTv));
        assert!(cut.warnings.iter().any(|w| w.contains("music")));

        // Parity: unreachable qBit + disconnected Plex must warn and score < 100
        let live_unhealthy = MonarrLiveSnapshot {
            catalog_items: 0,
            tv_items: 0,
            movie_items: 0,
            quality_profiles: 0,
            custom_formats: 0,
            indexers_total: 1,
            native_indexers: 1,
            transfers_total: 0,
            qbit_reachable: false,
            plex_connected: false,
            sealed_vault_keys: vec![
                "clients.qbittorrent.password".into(),
                "plex.token".into(),
                "arr_sync.lidarr.api_key".into(),
            ],
            tracker_routes: [
                ("broadcasthe.net".into(), TransferBackendKind::Qbittorrent),
                ("landof.tv".into(), TransferBackendKind::Qbittorrent),
            ]
            .into_iter()
            .collect(),
        };
        let bad_score = compute_parity_scorecard(&report, &topo, &live_unhealthy);
        assert_eq!(bad_score.readiness, CutoverReadiness::ReadyWithWarnings);
        assert!(bad_score.overall_score < 100);

        // Parity: missing landof.tv from tracker_routes blocks cutover!
        let mut live_missing_landof = live_unhealthy.clone();
        live_missing_landof.qbit_reachable = true;
        live_missing_landof.plex_connected = true;
        live_missing_landof.tracker_routes.remove("landof.tv");
        let blocked_score = compute_parity_scorecard(&report, &topo, &live_missing_landof);
        assert_eq!(blocked_score.readiness, CutoverReadiness::Blocked);
    }

    #[tokio::test]
    async fn manual_remote_ssrf_guard_rejects_metadata_and_file_urls() {
        let req = DiscoverRequest {
            search_roots: Vec::new(),
            compose_files: Vec::new(),
            docker_socket: None,
            docker_host: Some("http://169.254.169.254/latest/meta-data".into()),
            probe_localhost: false,
            use_default_paths: false,
            remote_apps: vec![
                ManualRemoteApp {
                    kind: UpstreamAppKind::Sonarr,
                    url: "http://169.254.169.254/latest".into(),
                    name: Some("MetaEvil".into()),
                    config_dir: None,
                },
                ManualRemoteApp {
                    kind: UpstreamAppKind::Radarr,
                    url: "file:///etc/passwd".into(),
                    name: Some("FileEvil".into()),
                    config_dir: None,
                },
            ],
        };
        let bundle = discover_and_harvest(&req).await;
        assert!(!bundle.report.docker_available);
        assert!(bundle
            .report
            .docker_error
            .as_deref()
            .unwrap_or("")
            .contains("SSRF"));
        for app in &bundle.report.apps {
            assert!(app.url.is_none());
            assert!(!app.reachable);
        }
    }
}
