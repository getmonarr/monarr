mod backup;
mod client_inventory;
pub use backup::verify_transition_backup;
pub mod cutover;
pub mod discover;
pub mod dispatcharr;
mod eligibility;
pub mod fence;
pub mod harvesters;
pub mod lidarr;
pub mod parity;
pub mod plan;
pub mod quiescence;
pub mod readarr;
pub mod topology;
pub mod types;

pub use cutover::{
    build_cutover_patch, build_cutover_patch_with_options, build_fenced_cutover_plan,
};
pub use discover::{
    discover_raw_stack, infer_app_kind, is_running_in_container, parse_compose_file,
    parse_unraid_template,
};
pub use dispatcharr::{
    apply_dispatcharr_import, diff_dispatcharr_import, harvest_dispatcharr_api,
    new_dispatcharr_discovered_app, rollback_dispatcharr_import, DispatcharrCredentials,
    DispatcharrImportDiff, DispatcharrImportOutcome, DispatcharrRollbackOutcome,
};
pub use eligibility::{instance_capabilities, join_url_base, InstanceCapability};
pub use fence::{
    canonical_paths_overlap, collect_protected_resources, compute_fence_fingerprints,
    compute_plan_digest, evaluate_cutover_exclusivity, is_local_quiescence_observer,
    normalize_canonical_root, required_writer_ids_for_cutover, required_writer_ids_for_journal,
    revalidate_journal_for_write, revalidate_journal_static_checks,
    validate_fence_observer_evidence, ExclusivityCheckInput, ExclusivityVerdict,
    ExpectedPriorValues, ExternalHighWaterMark, ExternalHookClaim, ExternalSchedulerClaim,
    FenceEvidenceInput, FenceEvidenceValidation, FenceFingerprints, FenceValidationContext,
    FencedCutoverPlan, ObservedFenceRecord, ObservedWriterStatus, ProtectedResourceClaim,
    ProtectedResourceGraph, ProtectedResourceId, ReadbackVerification, ResourceConflict,
    ResourceConflictKind, ResourceEffect, ResourceSourceKind, StepOutcome, StepStatus,
    WriterFenceJournal, WriterOwnershipState, WriterRuntimeState,
    DEFAULT_LOCAL_QUIESCENCE_REFRESH_SECONDS, DEFAULT_MAX_FENCE_AGE_SECONDS,
    LOCAL_QUIESCENCE_OBSERVER_ID, LOCAL_QUIESCENCE_OBSERVER_KIND,
    LOCAL_QUIESCENCE_VERIFICATION_METHOD, WRITER_FENCE_JOURNAL_KV_KEY,
};
pub use harvesters::{
    harvest_all_apps, is_strict_whitelist_domain, open_sqlite_snapshot, scrub_url_secrets,
};
pub use parity::{collect_unresolved_secrets, compute_parity_scorecard};
pub use plan::{
    build_artifacts, build_artifacts_with_options, build_proxy_snippets,
    build_proxy_snippets_for_target, build_runbooks, build_transition_plan,
    build_transition_plan_with_options, catalog_proxy_snippets, module_config_key,
    preferred_default_backend,
};
pub use quiescence::{
    local_baseline_high_water_mark, probe_local_arr_quiescence,
    probe_local_arr_quiescence_with_options, LocalQuiescenceProbeOptions,
    LocalQuiescenceProbeReport, LocalQuiescenceStatus, DEFAULT_LOCAL_QUIESCENCE_PROBE_TIMEOUT,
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
    harvest_stack(discover_raw_stack(req).await).await
}

async fn harvest_stack(raw: discover::RawDiscoveredStack) -> DiscoveryBundle {
    let mut warnings = raw.warnings;
    let mut apps = raw.apps;
    let mut harvest = match tokio::task::spawn_blocking(move || {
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

    harvest
        .ecosystem
        .preserved_download_clients
        .extend(raw.preserved_download_clients);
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

    async fn local_inventory(root: &Path) -> DiscoveryBundle {
        let (apps, preserved_download_clients) =
            discover::discover_local_filesystem(&[root.to_owned()]);
        harvest_stack(discover::RawDiscoveredStack {
            apps,
            preserved_download_clients,
            docker_available: false,
            docker_error: None,
            warnings: Vec::new(),
        })
        .await
    }

    #[tokio::test]
    async fn preserved_clients_servarr_rows_never_select_adapters_or_cross_enrich() {
        use PreservedClientKind::*;
        let root = tempdir().unwrap();
        let db =
            create_servarr_fixture(root.path(), "sonarr", "sonarr.db", "Sonarr", 8989, "", true);
        Connection::open(&db).unwrap().execute_batch(r#"
            UPDATE DownloadClients SET Enable=0;
            INSERT INTO DownloadClients VALUES
            (2,'qBittorrent','Deluge','{"host":"private.invalid","password":"sensitive","apiKey":"sensitive"}',1),
            (3,'http://private.invalid/sensitive','RTorrent','bad settings',0),
            (4,'Transmission','Aria2',NULL,NULL),
            (5,'qBit','monarr-bt','{"host":"private.invalid","password":"sensitive"}',1),
            (6,'Transmission','Other.Transmission','{"host":"private.invalid","password":"sensitive"}',1);
        "#).unwrap();
        let before = std::fs::read(&db).unwrap();
        let DiscoveryBundle { report, secrets } = local_inventory(root.path()).await;
        assert!(secrets.is_empty());
        assert_eq!(report.apps.len(), 1);
        assert!(report.ecosystem.download_clients.is_empty());
        let plan = build_transition_plan(&report, &TopologyReport::default());
        let rows = &plan.preserved_download_clients;
        assert_eq!(rows, &report.ecosystem.preserved_download_clients);
        assert_eq!(
            rows.iter().map(|r| r.engine).collect::<Vec<_>>(),
            [Deluge, Rtorrent, Aria2, MonarrBt, Unknown]
        );
        assert_eq!(rows[1].source_enabled, Some(false));
        assert_eq!(rows[2].source_enabled, None);
        assert_eq!(
            rows[3].disposition,
            ClientDisposition::HistoricalDisabledReadOnly
        );
        assert_eq!(
            rows[0].evidence,
            ClientEvidence::Servarr {
                application: UpstreamAppKind::Sonarr,
                row_id: 2
            }
        );
        assert!(plan.default_backend.is_none());
        assert!(!plan.recommended_modules.contains(&ModuleId::BtExternal));
        assert!(plan.shadow_config_patch.get("clients").is_none());
        assert!(
            plan.artifacts.stop_commands.is_empty() && plan.artifacts.rollback_commands.is_empty()
        );
        let cut = build_cutover_patch(&report, &CutoverRequest::default());
        assert!(cut.domains.is_empty() && cut.stop_commands.is_empty());
        assert!(cut
            .warnings
            .iter()
            .any(|w| w.contains("unsupported download client")));
        let parity = compute_parity_scorecard(
            &report,
            &TopologyReport::default(),
            &MonarrLiveSnapshot::default(),
        );
        assert!(parity
            .dimensions
            .iter()
            .any(|d| d.key == "preserved_download_clients"
                && d.upstream_count == 5
                && d.monarr_count == 0));
        let rendered = serde_json::to_string(&(&report, &plan, &cut, &parity)).unwrap();
        assert!(!rendered.contains("sensitive") && !rendered.contains("private.invalid"));
        assert_eq!(before, std::fs::read(&db).unwrap());

        // A genuine enabled qBittorrent client coexists with archived records.
        Connection::open(&db)
            .unwrap()
            .execute_batch("UPDATE DownloadClients SET Enable=(Id=1)")
            .unwrap();
        let mixed = local_inventory(root.path()).await;
        assert_eq!(mixed.report.ecosystem.download_clients.len(), 1);
        assert!(!mixed.secrets.is_empty());
        assert!(mixed
            .secrets
            .iter()
            .all(|s| s.value.expose_secret() == "super_secret_qb_pw"));
        let refreshed = build_transition_plan(&mixed.report, &TopologyReport::default());
        assert_eq!(refreshed.preserved_download_clients.len(), 5);
        assert_eq!(
            refreshed.default_backend,
            Some(TransferBackendKind::Qbittorrent)
        );
        assert_eq!(
            refreshed.shadow_config_patch["clients"]["qbittorrent"]["read_only"],
            true
        );
        let cut = build_cutover_patch(&mixed.report, &CutoverRequest::default());
        assert!(!cut
            .warnings
            .iter()
            .any(|w| w.contains("unsupported download client")));
    }

    #[tokio::test]
    async fn preserved_clients_local_exports_require_explicit_evidence_and_reload_old_plans() {
        use std::fs;
        let root = tempdir().unwrap();
        for (path, data) in [
            ("monarr.toml", "[modules]\nbt_native=true\n[bt_native]\nurl='http://sensitive.invalid'"),
            ("old/monarr.toml", "[clients]\ndefault_backend='monarr-bt'\n[clients.tracker_routes]\nprivate='native_bt'"),
            ("unrelated/monarr.toml", "[bt]\nenabled=true"),
            ("deluge/core.conf", "{\"file\":1}\n{\"daemon_port\":58846,\"listen_ports\":[1,2],\"password\":\"sensitive\"}"),
            ("another/deluge/core.conf", "{\"port\":58846}"),
            (".rtorrent.rc", "network.xmlrpc.dialect.set = i8"),
            ("aria2.conf", "rpc-secret=sensitive"),
        ] {
            let file = root.path().join(path);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, data).unwrap();
        }
        let DiscoveryBundle { report, secrets } = local_inventory(root.path()).await;
        assert!(report.apps.is_empty() && secrets.is_empty());
        let plan = build_transition_plan(&report, &TopologyReport::default());
        let rows = &plan.preserved_download_clients;
        assert_eq!(rows.len(), 5);
        assert_eq!(
            rows.iter()
                .filter(|r| r.engine == PreservedClientKind::MonarrBt)
                .count(),
            2
        );
        assert!(rows
            .iter()
            .all(|r| r.evidence == ClientEvidence::LocalConfig));
        assert!(
            plan.default_backend.is_none() && plan.shadow_config_patch.get("clients").is_none()
        );
        let serialized = serde_json::to_string(&(&report, &plan)).unwrap();
        assert!(!serialized.contains("sensitive"));
        let (reopened, reloaded): (DiscoveryReport, TransitionPlan) =
            serde_json::from_str(&serialized).unwrap();
        assert_eq!(rows, &reopened.ecosystem.preserved_download_clients);
        assert_eq!(rows, &reloaded.preserved_download_clients);
        let mut legacy = serde_json::to_value(plan).unwrap();
        legacy
            .as_object_mut()
            .unwrap()
            .remove("preserved_download_clients");
        let loaded: TransitionPlan = serde_json::from_value(legacy).unwrap();
        assert!(loaded.preserved_download_clients.is_empty());
        assert!(serde_json::to_value(loaded)
            .unwrap()
            .get("preserved_download_clients")
            .is_none());
    }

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
        assert!(parsed_toml.usenet.queues.is_empty());
        assert!(plan.shadow_config_patch.pointer("/usenet/queues").is_none());
        assert!(!plan.artifacts.monarr_toml.contains("[[usenet.queues]]"));
        assert!(!parsed_toml.modules.usenet);
        assert_eq!(parsed_toml.usenet.servers.len(), 1);
        assert_eq!(parsed_toml.usenet.servers[0].host, "news.example.com");
        assert_eq!(parsed_toml.usenet.download_dir, dl_dir);
        assert!(parsed_toml.modules.media_tv && parsed_toml.modules.media_movies);
        assert!(!parsed_toml.arr_sync.iter().any(|a| matches!(
            a.kind,
            monarr_core::config::ArrAppKind::Sonarr | monarr_core::config::ArrAppKind::Radarr
        )));
        assert!(plan
            .shadow_config_patch
            .get("arr_sync")
            .and_then(|v| v.as_array())
            .is_none_or(|items| items
                .iter()
                .all(|item| !matches!(item["kind"].as_str(), Some("sonarr" | "radarr")))));
        assert!(!plan.artifacts.monarr_toml.contains("kind = \"sonarr\""));
        assert!(!plan.artifacts.monarr_toml.contains("kind = \"radarr\""));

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
        assert_eq!(scorecard.readiness, CutoverReadiness::Blocked);
        assert!(scorecard.overall_score < 100);
        assert!(plan.artifacts.stop_commands.is_empty());
        assert!(plan.artifacts.rollback_commands.is_empty());

        let cut = build_cutover_patch(
            &bundle.report,
            &CutoverRequest {
                domains: vec![CutoverDomain::Tv],
                enable_compat_shims: true,
                migrate_non_whitelist_transfers: false,
                dry_run: true,
            },
        );
        assert!(cut.stop_commands.is_empty());
        assert_eq!(cut.config_patch["media"]["tv_automation_dry_run"], false);
        assert_eq!(cut.config_patch["web"]["enable_sonarr_compat"], true);
        for snippet in [
            cut.proxy_snippets.caddy,
            cut.proxy_snippets.nginx,
            cut.proxy_snippets.traefik,
        ] {
            assert!(snippet.contains("/sonarr"));
            assert!(!snippet.contains("/radarr") && !snippet.contains("/qbit"));
        }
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

        // Retired Radarr must not be cross-enriched with outgoing arr_sync or implicit compat key
        assert!(!bundle
            .secrets
            .iter()
            .any(|s| s.vault_key == "arr_sync.radarr.api_key"
                || s.vault_key == "arr_sync.sonarr.api_key"
                || s.vault_key == "web.radarr_compat_api_key"
                || s.value.expose_secret() == "radarr_cross_secret"));
        assert!(bundle
            .secrets
            .iter()
            .any(|s| s.vault_key == "web.sonarr_compat_api_key"
                && s.value.expose_secret() == "sonarr_v4_secret"));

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
                 INSERT INTO irc_network VALUES (3, 'OFF', 'irc.off.example', 6697, 1, 'monarr_off', '', '', '', '', 0);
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

        // Monarr would connect to a network in its settings, so a disabled one is left out.
        assert_eq!(bundle.report.ecosystem.irc_networks.len(), 3);
        let plan = build_transition_plan(&bundle.report, &TopologyReport::default());
        let nets = plan.shadow_config_patch["racer"]["irc_networks"].as_array();
        let names: Vec<_> = nets.unwrap().iter().map(|n| &n["name"]).collect();
        assert_eq!(names, ["PTP", "RED"]);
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
        assert!(cut.default_backend.is_none());
        assert_eq!(cut.config_patch, serde_json::json!({}));
        assert!(cut.domains.is_empty());
        assert!(cut.stop_commands.is_empty());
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
        assert_eq!(bad_score.readiness, CutoverReadiness::Blocked);
        assert!(bad_score.overall_score < 100);

        // Parity: missing landof.tv from tracker_routes blocks cutover!
        let mut live_missing_landof = live_unhealthy.clone();
        live_missing_landof.qbit_reachable = true;
        live_missing_landof.plex_connected = true;
        live_missing_landof.tracker_routes.remove("landof.tv");
        let blocked_score = compute_parity_scorecard(&report, &topo, &live_missing_landof);
        assert_eq!(blocked_score.readiness, CutoverReadiness::Blocked);
    }

    #[test]
    fn unsupported_catalogs_adapters_and_web_only_profiles_never_propose_retirement() {
        use UpstreamAppKind::*;
        let app = |kind: UpstreamAppKind| -> DiscoveredApp {
            serde_json::from_value(serde_json::json!({
                "id": kind.as_str(), "kind": kind, "name": kind.as_str(), "family": kind.family(),
                "url": "http://127.0.0.1:9999", "reachable": true, "sources": [],
                "mounts": [], "root_folders": [], "download_dirs": [], "vault_slots": [],
                "auth_status": AuthHarvestStatus::HarvestedFromConfig, "notes": []
            }))
            .unwrap()
        };
        let mut report = DiscoveryReport {
            discovered_at: chrono::Utc::now(),
            docker_available: false,
            docker_error: None,
            apps: vec![],
            ecosystem: Default::default(),
            secrets_sealed_count: 0,
            unresolved_secrets: vec![],
            warnings: vec![],
        };
        let check = |report: &DiscoveryReport| {
            let topology = TopologyReport::default();
            let score = compute_parity_scorecard(
                report,
                &topology,
                &MonarrLiveSnapshot {
                    qbit_reachable: true,
                    ..Default::default()
                },
            );
            assert!(score.overall_score < 100);
            assert_eq!(score.readiness, CutoverReadiness::Blocked);
            let cut = build_cutover_patch(report, &CutoverRequest::default());
            assert!(cut.stop_commands.is_empty() && cut.domains.is_empty());
            assert_eq!(cut.config_patch, serde_json::json!({}));
            let artifacts = build_transition_plan(report, &topology).artifacts;
            assert!(artifacts.stop_commands.is_empty());
            assert!(artifacts.caddy_snippet.is_empty());
            assert!(artifacts.nginx_snippet.is_empty());
            assert!(artifacts.traefik_snippet.is_empty());
        };
        report.apps = vec![app(Lidarr), app(Readarr)];
        check(&report);
        report.apps = vec![
            app(Sabnzbd),
            app(Nzbget),
            app(Qbittorrent),
            app(Transmission),
        ];
        check(&report);
        report.apps = vec![app(Sonarr)];
        check(&report);
        report.apps[0]
            .metadata
            .insert("db_series_count".into(), serde_json::json!(0));
        check(&report);
        let rows = instance_capabilities(&report, &[], &monarr_core::MonarrConfig::default());
        assert_eq!(rows[0].inventory_count, Some(0));
        assert!(rows[0]
            .blockers
            .iter()
            .any(|b| b.contains("empty inventory")));
        assert!(rows[0].blockers.iter().any(|b| b.contains("root")));
        report.apps[0]
            .metadata
            .insert("db_series_count".into(), serde_json::json!(1));
        report.apps[0]
            .root_folders
            .push(PathBuf::from("/synthetic/tv"));
        let plan = build_cutover_patch(&report, &CutoverRequest::default());
        assert_eq!(
            plan.config_patch,
            serde_json::json!({
                "modules": {"media_tv":true},
                "media": {"tv_automation_enabled":true, "tv_automation_dry_run":false},
                "web": {"enable_sonarr_compat":true}
            })
        );
        assert!(plan.stop_commands.is_empty());
        let mut twin = report.apps[0].clone();
        twin.id = "sonarr-2".into();
        report.apps.push(twin);
        check(&report);
        report.apps.pop();
        let web = vec![ModuleId::Web];
        let cut = build_cutover_patch_with_options(
            &report,
            &CutoverRequest::default(),
            &CutoverOptions {
                compiled_modules: Some(web.clone()),
            },
        );
        assert_eq!(cut.skipped_modules, [ModuleId::MediaTv]);
        assert!(cut.domains.is_empty() && cut.proxy_snippets.nginx.is_empty());
        assert_eq!(cut.config_patch, serde_json::json!({}));
        let shadow = build_transition_plan_with_options(
            &report,
            &TopologyReport::default(),
            &TransitionPlanOptions {
                compiled_modules: Some(web),
                ..Default::default()
            },
        );
        assert_eq!(shadow.shadow_config_patch, serde_json::json!({}));
        let exported: monarr_core::MonarrConfig =
            toml::from_str(&shadow.artifacts.monarr_toml).unwrap();
        assert!(!exported.modules.media_tv && exported.arr_sync.is_empty());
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

    fn synthetic_seerr_app(
        id: &str,
        kind: UpstreamAppKind,
        port: u16,
        config_dir: PathBuf,
    ) -> DiscoveredApp {
        DiscoveredApp {
            id: id.into(),
            kind,
            name: format!("Synthetic {}", kind.display_name()),
            family: AppFamily::MediaAndCompanions,
            sources: vec![DiscoverySource::LocalFilesystem],
            url: Some(format!("http://127.0.0.1:{port}")),
            candidate_urls: Vec::new(),
            url_base: None,
            port: Some(port),
            reachable: false,
            container_id: None,
            container_name: None,
            container_image: None,
            container_running: None,
            compose_file: None,
            compose_service: None,
            unraid_template: None,
            config_dir: Some(config_dir),
            config_file: None,
            db_file: None,
            mounts: Vec::new(),
            root_folders: Vec::new(),
            download_dirs: Vec::new(),
            username: None,
            vault_slots: Vec::new(),
            auth_status: AuthHarvestStatus::NoAuthRequired,
            recommended_modules: kind.recommended_modules().to_vec(),
            notes: Vec::new(),
            metadata: BTreeMap::new(),
        }
    }

    fn create_seerr_sqlite_fixture(
        root: &Path,
        dir_name: &str,
        decoy_token: &str,
        schema_and_seed_sql: &str,
    ) -> (PathBuf, PathBuf) {
        let dir = root.join(dir_name);
        let db_dir = dir.join("db");
        std::fs::create_dir_all(&db_dir).unwrap();
        std::fs::write(
            dir.join("settings.json"),
            format!(r#"{{"main":{{"apiKey":"{decoy_token}"}}}}"#),
        )
        .unwrap();
        let db_path = db_dir.join("db.sqlite3");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE user (
                id INTEGER PRIMARY KEY,
                userType INTEGER,
                permissions INTEGER,
                movieQuotaLimit INTEGER,
                movieQuotaDays INTEGER,
                tvQuotaLimit INTEGER,
                tvQuotaDays INTEGER
             );
             CREATE TABLE media (
                id INTEGER PRIMARY KEY,
                tmdbId INTEGER,
                tvdbId INTEGER
             );
             CREATE TABLE media_request (
                id INTEGER PRIMARY KEY,
                status INTEGER,
                createdAt TEXT,
                updatedAt TEXT,
                type TEXT,
                mediaId INTEGER,
                requestedById INTEGER,
                modifiedById INTEGER,
                is4k INTEGER
             );
             CREATE TABLE season_request (
                id INTEGER PRIMARY KEY,
                requestId INTEGER,
                seasonNumber INTEGER,
                status INTEGER
             );",
        )
        .unwrap();
        conn.execute_batch(schema_and_seed_sql).unwrap();
        (dir, db_path)
    }

    #[test]
    fn seerr_request_previews_preserve_distinct_sources_quotas_missing_owners_and_zero_secrets() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();

        let (overseerr_dir, overseerr_db) = create_seerr_sqlite_fixture(
            root,
            "overseerr",
            "decoy_overseerr_token_1",
            "INSERT INTO user VALUES (1, 1, 32, 17, 29, 37, 43);
             INSERT INTO media VALUES (1, 550, NULL), (2, 1396, 81189);
             INSERT INTO media_request VALUES
                (1, 1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', 'movie', 1, 1, NULL, 0),
                (2, 2, '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z', 'tv', 2, 1, 1, 0),
                (3, 3, '2026-01-03T00:00:00Z', '2026-01-03T00:00:00Z', 'movie', 1, NULL, 1, 1),
                (4, 4, '2026-01-04T00:00:00Z', '2026-01-04T00:00:00Z', 'tv', 2, 999, NULL, 0);
             INSERT INTO season_request VALUES (1, 2, 1, 2);",
        );

        let (jellyseerr_dir, jellyseerr_db) = create_seerr_sqlite_fixture(
            root,
            "jellyseerr",
            "decoy_jellyseerr_token_2",
            "INSERT INTO user VALUES (1, 1, 64, 53, 61, 71, 83);
             INSERT INTO media VALUES (1, 603, NULL), (2, 1399, 121361);
             INSERT INTO media_request VALUES
                (1, 1, '2026-02-01T00:00:00Z', '2026-02-01T00:00:00Z', 'movie', 1, 1, NULL, 0),
                (2, 1, '2026-02-02T00:00:00Z', '2026-02-02T00:00:00Z', 'tv', 2, NULL, NULL, 1),
                (3, 5, '2026-02-03T00:00:00Z', '2026-02-03T00:00:00Z', 'movie', 1, 1, 1, 0),
                (4, 99, '2026-02-04T00:00:00Z', '2026-02-04T00:00:00Z', 'tv', 2, 888, NULL, 0);
             INSERT INTO season_request VALUES (1, 2, 1, 1);",
        );

        let overseerr_before = std::fs::read(&overseerr_db).unwrap();
        let jellyseerr_before = std::fs::read(&jellyseerr_db).unwrap();

        let mut apps_first = vec![
            synthetic_seerr_app(
                "overseerr-a",
                UpstreamAppKind::Overseerr,
                5055,
                overseerr_dir.clone(),
            ),
            synthetic_seerr_app(
                "jellyseerr-b",
                UpstreamAppKind::Jellyseerr,
                5056,
                jellyseerr_dir.clone(),
            ),
        ];
        let out_first = harvest_all_apps(&mut apps_first);

        let mut apps_second = vec![
            synthetic_seerr_app(
                "overseerr-a",
                UpstreamAppKind::Overseerr,
                5055,
                overseerr_dir,
            ),
            synthetic_seerr_app(
                "jellyseerr-b",
                UpstreamAppKind::Jellyseerr,
                5056,
                jellyseerr_dir,
            ),
        ];
        let out_second = harvest_all_apps(&mut apps_second);

        assert_eq!(out_first.ecosystem.request_previews.len(), 2);
        assert_eq!(out_first.ecosystem.seerr_pending_requests, 3);
        assert_eq!(out_second.ecosystem.seerr_pending_requests, 3);

        let serialized_first = serde_json::to_value(&out_first.ecosystem.request_previews).unwrap();
        let serialized_second =
            serde_json::to_value(&out_second.ecosystem.request_previews).unwrap();
        assert_eq!(serialized_first, serialized_second);

        let rendered = serde_json::to_string(&out_first.ecosystem.request_previews).unwrap();
        assert!(rendered.contains("overseerr-a"));
        assert!(rendered.contains("jellyseerr-b"));
        for quota_marker in ["17", "29", "37", "43", "53", "61", "71", "83"] {
            assert!(
                rendered.contains(quota_marker),
                "expected quota window value {quota_marker} in request_previews: {rendered}"
            );
        }
        for missing_owner_media in ["550", "1399"] {
            assert!(
                rendered.contains(missing_owner_media),
                "expected request with missing owner for media {missing_owner_media} to be preserved: {rendered}"
            );
        }

        let eco_rendered = serde_json::to_string(&out_first.ecosystem).unwrap();
        for decoy in ["decoy_overseerr_token_1", "decoy_jellyseerr_token_2"] {
            assert!(!rendered.contains(decoy));
            assert!(!eco_rendered.contains(decoy));
        }

        assert_eq!(overseerr_before, std::fs::read(&overseerr_db).unwrap());
        assert_eq!(jellyseerr_before, std::fs::read(&jellyseerr_db).unwrap());
        assert!(!overseerr_db.with_file_name("db.sqlite3-shm").exists());
        assert!(!jellyseerr_db.with_file_name("db.sqlite3-shm").exists());
    }

    #[test]
    fn seerr_request_previews_handle_missing_tables_gracefully() {
        let tmp = tempdir().unwrap();
        let dir = tmp.path().join("overseerr-empty");
        let db_dir = dir.join("db");
        std::fs::create_dir_all(&db_dir).unwrap();
        let db_path = db_dir.join("db.sqlite3");
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch("CREATE TABLE unrelated (id INTEGER PRIMARY KEY);")
                .unwrap();
        }
        let before = std::fs::read(&db_path).unwrap();

        let mut apps = vec![synthetic_seerr_app(
            "overseerr-empty",
            UpstreamAppKind::Overseerr,
            5055,
            dir,
        )];
        let out = harvest_all_apps(&mut apps);

        assert_eq!(out.ecosystem.seerr_pending_requests, 0);
        assert!(out.ecosystem.request_previews.len() <= 1);
        assert_eq!(before, std::fs::read(&db_path).unwrap());
    }

    #[tokio::test]
    async fn mixed_offline_retired_usenet_and_qbit_plan_is_deterministic_and_secret_safe() {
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
        let sonarr_cfg = root.join("sonarr/config.xml");

        // Legitimate qBittorrent with its own download directory
        let qb_dl_dir = root.join("media/downloads");
        std::fs::create_dir_all(&qb_dl_dir).unwrap();
        let qb_dir = root.join("qbittorrent/qBittorrent");
        std::fs::create_dir_all(qb_dir.join("BT_backup")).unwrap();
        let qb_conf = qb_dir.join("qBittorrent.conf");
        std::fs::write(
            &qb_conf,
            format!(
                "[Preferences]\nWebUI\\Port=8080\nWebUI\\Username=legit_qbit_user\nDownloads\\SavePath={}\n",
                qb_dl_dir.display()
            ),
        )
        .unwrap();
        std::fs::write(qb_dir.join("BT_backup/legit.torrent"), b"d8:announce0:e").unwrap();

        // Retired downloaders with legacy paths, distinctive login markers, enabled NNTP creds, and disabled providers
        let sab_complete_dir = root.join("legacy-sab/complete");
        let sab_download_dir = root.join("legacy-sab/incomplete");
        let nzbget_dest_dir = root.join("legacy-nzbget/dest");
        std::fs::create_dir_all(&sab_complete_dir).unwrap();
        std::fs::create_dir_all(&sab_download_dir).unwrap();
        std::fs::create_dir_all(&nzbget_dest_dir).unwrap();

        let sab_dir = root.join("sabnzbd");
        std::fs::create_dir_all(&sab_dir).unwrap();
        let sab_ini = sab_dir.join("sabnzbd.ini");
        std::fs::write(
            &sab_ini,
            format!(
                "[misc]\n\
                 port = 8081\n\
                 url_base = /sab-legacy-ui\n\
                 api_key = sab_login_api_key_marker\n\
                 nzb_key = sab_nzb_key_marker\n\
                 username = sab_webui_login_marker\n\
                 password = sab_webui_pw_marker\n\
                 complete_dir = {}\n\
                 download_dir = {}\n\
                 [servers]\n\
                 [[news.sab-primary.example]]\n\
                 host = news.sab-primary.example\n\
                 port = 563\n\
                 ssl = 1\n\
                 username = sab_nntp_user\n\
                 password = sab_nntp_secret_pw\n\
                 connections = 20\n\
                 priority = 0\n\
                 retention = 1500\n\
                 enable = 1\n\
                 [[news.sab-disabled.example]]\n\
                 host = news.sab-disabled.example\n\
                 port = 563\n\
                 ssl = 1\n\
                 username = sab_disabled_user\n\
                 password = sab_disabled_nntp_pw\n\
                 connections = 10\n\
                 priority = 1\n\
                 enable = 0\n",
                sab_complete_dir.display(),
                sab_download_dir.display(),
            ),
        )
        .unwrap();

        let nzbget_dir = root.join("nzbget");
        std::fs::create_dir_all(&nzbget_dir).unwrap();
        let nzbget_conf = nzbget_dir.join("nzbget.conf");
        std::fs::write(
            &nzbget_conf,
            format!(
                "ControlPort=6789\n\
                 ControlUsername=nzbget_control_user_marker\n\
                 ControlPassword=nzbget_control_pw_marker\n\
                 DestDir={}\n\
                 Server1.Active=yes\n\
                 Server1.Name=NzbgetPrimary\n\
                 Server1.Host=news.nzbget-primary.example\n\
                 Server1.Port=563\n\
                 Server1.Encryption=yes\n\
                 Server1.Username=nzbget_nntp_user\n\
                 Server1.Password=nzbget_nntp_secret_pw\n\
                 Server1.Connections=12\n\
                 Server1.Level=0\n\
                 Server1.Retention=2000\n\
                 Server2.Active=no\n\
                 Server2.Name=NzbgetDisabled\n\
                 Server2.Host=news.nzbget-disabled.example\n\
                 Server2.Port=563\n\
                 Server2.Encryption=yes\n\
                 Server2.Username=nzbget_disabled_user\n\
                 Server2.Password=nzbget_disabled_nntp_pw\n\
                 Server2.Connections=8\n",
                nzbget_dest_dir.display(),
            ),
        )
        .unwrap();

        let snapshot_bytes = |paths: &[&Path]| -> Vec<Vec<u8>> {
            paths.iter().map(|p| std::fs::read(p).unwrap()).collect()
        };
        let tracked_sources = [
            sonarr_db.as_path(),
            sonarr_cfg.as_path(),
            qb_conf.as_path(),
            sab_ini.as_path(),
            nzbget_conf.as_path(),
        ];
        let before_bytes = snapshot_bytes(&tracked_sources);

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
        let topology = analyze_topology(&bundle.report);
        let plan = build_transition_plan(&bundle.report, &topology);

        // Deterministic replay check
        let bundle_replay = discover_and_harvest(&req).await;
        let topology_replay = analyze_topology(&bundle_replay.report);
        let plan_replay = build_transition_plan(&bundle_replay.report, &topology_replay);

        assert_eq!(before_bytes, snapshot_bytes(&tracked_sources));
        assert!(!root.join("sonarr/sonarr.db-shm").exists());
        assert!(!root.join("sonarr/sonarr.db-wal").exists());

        let normalize_secrets = |entries: &[HarvestedSecretEntry]| {
            let mut rows: Vec<(String, String, String, String)> = entries
                .iter()
                .map(|s| {
                    (
                        s.vault_key.clone(),
                        s.app_id.clone(),
                        s.field.clone(),
                        s.value.expose_secret().to_string(),
                    )
                })
                .collect();
            rows.sort();
            rows
        };
        assert_eq!(
            normalize_secrets(&bundle.secrets),
            normalize_secrets(&bundle_replay.secrets)
        );
        assert_eq!(
            serde_json::to_value(&bundle.report.ecosystem).unwrap(),
            serde_json::to_value(&bundle_replay.report.ecosystem).unwrap()
        );
        assert_eq!(
            topology.resolved_download_roots,
            topology_replay.resolved_download_roots
        );
        assert_eq!(plan.recommended_modules, plan_replay.recommended_modules);
        assert_eq!(plan.shadow_config_patch, plan_replay.shadow_config_patch);
        assert_eq!(
            plan.artifacts.monarr_toml,
            plan_replay.artifacts.monarr_toml
        );

        // Secrets: NNTP server passwords + qBittorrent password present; SAB api_key & NZBGet ControlPassword absent
        assert!(bundle.secrets.iter().any(|s| {
            s.vault_key == "usenet.news.sab-primary.example.password"
                && s.value.expose_secret() == "sab_nntp_secret_pw"
        }));
        assert!(bundle.secrets.iter().any(|s| {
            s.vault_key == "usenet.news.nzbget-primary.example.password"
                && s.value.expose_secret() == "nzbget_nntp_secret_pw"
        }));
        assert!(bundle.secrets.iter().any(|s| {
            s.vault_key == "clients.qbittorrent.password"
                && s.value.expose_secret() == "super_secret_qb_pw"
        }));

        for forbidden_secret in [
            "sab_login_api_key_marker",
            "sab_nzb_key_marker",
            "sab_webui_pw_marker",
            "nzbget_control_pw_marker",
            "sab_disabled_nntp_pw",
            "nzbget_disabled_nntp_pw",
        ] {
            assert!(
                !bundle
                    .secrets
                    .iter()
                    .any(|s| s.value.expose_secret() == forbidden_secret),
                "forbidden retired/disabled secret '{forbidden_secret}' must not be in bundle.secrets"
            );
        }
        let expected_vault_keys = BTreeSet::from([
            "web.sonarr_compat_api_key",
            "clients.qbittorrent.password",
            "usenet.news.sab-primary.example.password",
            "usenet.news.nzbget-primary.example.password",
        ]);
        let expected_usenet_keys = BTreeSet::from([
            "usenet.news.sab-primary.example.password",
            "usenet.news.nzbget-primary.example.password",
        ]);
        for (label, secrets) in [
            ("fresh", &bundle.secrets),
            ("replay", &bundle_replay.secrets),
        ] {
            let actual_vault_keys: BTreeSet<&str> =
                secrets.iter().map(|s| s.vault_key.as_str()).collect();
            assert_eq!(
                secrets.len(),
                expected_vault_keys.len(),
                "{label} harvested secrets must not contain duplicate vault keys: {:?}",
                secrets
                    .iter()
                    .map(|s| s.vault_key.as_str())
                    .collect::<Vec<_>>()
            );
            assert_eq!(
                actual_vault_keys, expected_vault_keys,
                "{label} harvested vault keys must match exact allowlist"
            );

            let usenet_keys: BTreeSet<&str> = secrets
                .iter()
                .filter(|s| s.vault_key.starts_with("usenet."))
                .map(|s| s.vault_key.as_str())
                .collect();
            assert_eq!(
                usenet_keys, expected_usenet_keys,
                "{label} usenet vault keys must contain only the two enabled native NNTP slots"
            );

            assert!(
                !secrets.iter().any(|s| {
                    !s.vault_key.starts_with("usenet.")
                        && (s.vault_key.contains("sabnzbd") || s.vault_key.contains("nzbget"))
                }),
                "{label} retired downloader vault keys must not be harvested outside native usenet slots: {:?}",
                secrets
                    .iter()
                    .map(|s| s.vault_key.as_str())
                    .collect::<Vec<_>>()
            );
            assert!(
                secrets.iter().any(|s| {
                    s.vault_key == "web.sonarr_compat_api_key"
                        && s.value.expose_secret() == "super_secret_sonarr_api"
                }),
                "{label} desired Sonarr compat key must be preserved"
            );
            assert!(
                !secrets.iter().any(|s| {
                    s.vault_key.starts_with("arr_sync.")
                        || s.vault_key.ends_with(".api_key")
                        || s.vault_key.ends_with(".nzb_key")
                        || s.vault_key.ends_with(".control_password")
                        || s.vault_key.ends_with(".webui_password")
                        || (s.vault_key.starts_with("clients.")
                            && s.vault_key != "clients.qbittorrent.password")
                }),
                "{label} retired API or client credentials must not be harvested in any namespace: {:?}",
                secrets
                    .iter()
                    .map(|s| s.vault_key.as_str())
                    .collect::<Vec<_>>()
            );
        }

        // Generated settings: legitimate qBittorrent + enabled NNTP servers + non-retired download_dir
        let parsed_toml: monarr_core::MonarrConfig =
            toml::from_str(&plan.artifacts.monarr_toml).expect("valid generated monarr.toml");
        assert_eq!(
            parsed_toml.clients.default_backend,
            TransferBackendKind::Qbittorrent
        );
        let qbit_cfg = parsed_toml
            .clients
            .qbittorrent
            .as_ref()
            .expect("legitimate qBittorrent emitted");
        assert_eq!(qbit_cfg.url, "http://127.0.0.1:8080");
        assert_eq!(qbit_cfg.username, "legit_qbit_user");
        assert!(qbit_cfg.password.is_empty());

        assert_eq!(parsed_toml.usenet.download_dir, qb_dl_dir);
        let server_hosts: BTreeSet<&str> = parsed_toml
            .usenet
            .servers
            .iter()
            .map(|s| s.host.as_str())
            .collect();
        assert_eq!(
            server_hosts,
            BTreeSet::from(["news.sab-primary.example", "news.nzbget-primary.example"])
        );
        assert!(plan
            .artifacts
            .monarr_toml
            .contains("${secret:usenet.news.sab-primary.example.password}"));
        assert!(plan
            .artifacts
            .monarr_toml
            .contains("${secret:usenet.news.nzbget-primary.example.password}"));
        assert!(parsed_toml.arr_sync.iter().all(|a| !matches!(
            a.kind,
            monarr_core::config::ArrAppKind::Sonarr | monarr_core::config::ArrAppKind::Radarr
        )));

        // Generated plan & settings never point to retired downloader URLs/logins/folders or disabled providers
        let generated_settings = format!(
            "{}\n{}",
            serde_json::to_string(&plan.shadow_config_patch).unwrap(),
            plan.artifacts.monarr_toml
        );
        for forbidden_marker in [
            "sab_login_api_key_marker",
            "sab_nzb_key_marker",
            "sab_webui_login_marker",
            "sab_webui_pw_marker",
            "nzbget_control_user_marker",
            "nzbget_control_pw_marker",
            "/sab-legacy-ui",
            ":8081",
            ":6789",
            "legacy-sab",
            "legacy-nzbget",
            "news.sab-disabled.example",
            "sab_disabled_user",
            "sab_disabled_nntp_pw",
            "news.nzbget-disabled.example",
            "nzbget_disabled_user",
            "nzbget_disabled_nntp_pw",
            "sab_nntp_secret_pw",
            "nzbget_nntp_secret_pw",
            "super_secret_qb_pw",
            "super_secret_sonarr_api",
        ] {
            assert!(
                !generated_settings.contains(forbidden_marker),
                "generated settings must not contain '{forbidden_marker}'"
            );
        }

        let report_json = serde_json::to_string(&bundle.report).unwrap();
        for secret in [
            "sab_login_api_key_marker",
            "sab_nzb_key_marker",
            "sab_webui_pw_marker",
            "nzbget_control_pw_marker",
            "sab_disabled_nntp_pw",
            "nzbget_disabled_nntp_pw",
            "sab_nntp_secret_pw",
            "nzbget_nntp_secret_pw",
            "super_secret_qb_pw",
            "super_secret_sonarr_api",
        ] {
            assert!(
                !report_json.contains(secret),
                "DiscoveryReport must not leak secret '{secret}'"
            );
        }
    }

    #[tokio::test]
    async fn provider_host_spelling_with_retired_downloader_names_preserves_only_native_usenet_slots(
    ) {
        let tmp = tempdir().unwrap();
        let root = tmp.path();

        let sab_dir = root.join("sabnzbd");
        std::fs::create_dir_all(&sab_dir).unwrap();
        std::fs::write(
            sab_dir.join("sabnzbd.ini"),
            "[misc]\n\
             port = 8081\n\
             api_key = sab_retired_api_key\n\
             nzb_key = sab_retired_nzb_key\n\
             username = sab_retired_user\n\
             password = sab_retired_webui_pw\n\
             [servers]\n\
             [[news.sabnzbd-host.example]]\n\
             host = news.sabnzbd-host.example\n\
             port = 563\n\
             ssl = 1\n\
             username = sab_host_user\n\
             password = native_sabnzbd_host_pw\n\
             enable = 1\n",
        )
        .unwrap();

        let nzbget_dir = root.join("nzbget");
        std::fs::create_dir_all(&nzbget_dir).unwrap();
        std::fs::write(
            nzbget_dir.join("nzbget.conf"),
            "ControlPort=6789\n\
             ControlUsername=nzbget_retired_user\n\
             ControlPassword=nzbget_retired_control_pw\n\
             Server1.Active=yes\n\
             Server1.Name=NzbgetNamedHost\n\
             Server1.Host=news.nzbget-host.example\n\
             Server1.Port=563\n\
             Server1.Encryption=yes\n\
             Server1.Username=nzbget_host_user\n\
             Server1.Password=native_nzbget_host_pw\n",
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
        let bundle_replay = discover_and_harvest(&req).await;

        let expected_keys = BTreeSet::from([
            "usenet.news.sabnzbd-host.example.password",
            "usenet.news.nzbget-host.example.password",
        ]);
        for (label, secrets) in [
            ("fresh", &bundle.secrets),
            ("replay", &bundle_replay.secrets),
        ] {
            let actual_keys: BTreeSet<&str> =
                secrets.iter().map(|s| s.vault_key.as_str()).collect();
            assert_eq!(secrets.len(), expected_keys.len(), "{label} duplicate keys");
            assert_eq!(
                actual_keys, expected_keys,
                "{label} must emit only the two native usenet provider slots"
            );
            assert!(secrets.iter().any(|s| {
                s.vault_key == "usenet.news.sabnzbd-host.example.password"
                    && s.value.expose_secret() == "native_sabnzbd_host_pw"
            }));
            assert!(secrets.iter().any(|s| {
                s.vault_key == "usenet.news.nzbget-host.example.password"
                    && s.value.expose_secret() == "native_nzbget_host_pw"
            }));
            for retired in [
                "sab_retired_api_key",
                "sab_retired_nzb_key",
                "sab_retired_webui_pw",
                "nzbget_retired_control_pw",
            ] {
                assert!(
                    !secrets.iter().any(|s| s.value.expose_secret() == retired),
                    "{label} must not harvest retired credential '{retired}'"
                );
            }
        }

        let report_json = serde_json::to_string(&bundle.report).unwrap();
        for secret in [
            "sab_retired_api_key",
            "sab_retired_nzb_key",
            "sab_retired_webui_pw",
            "nzbget_retired_control_pw",
            "native_sabnzbd_host_pw",
            "native_nzbget_host_pw",
        ] {
            assert!(
                !report_json.contains(secret),
                "DiscoveryReport must not leak secret '{secret}'"
            );
        }
    }
}
