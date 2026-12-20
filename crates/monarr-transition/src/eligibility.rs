//! Discovery, eligibility for a local configuration change and evidence for
//! withdrawing a service are deliberately separate decisions.
use crate::types::{
    CutoverDomain as Domain, DiscoveredApp, DiscoveryReport, ModuleId, UpstreamAppKind as Kind,
};
use chrono::{DateTime, Utc};
use monarr_core::{ModuleDescriptor, MonarrConfig};
use serde::Serialize;

impl Kind {
    pub fn cutover_domain(self) -> Option<Domain> {
        Some(match self {
            Self::Sonarr => Domain::Tv,
            Self::Radarr => Domain::Movies,
            Self::Lidarr => Domain::Music,
            Self::Readarr | Self::Chaptarr => Domain::Books,
            Self::Bazarr => Domain::Subtitles,
            Self::Prowlarr | Self::Jackett => Domain::Indexers,
            Self::Autobrr => Domain::Racer,
            Self::CrossSeed => Domain::CrossSeed,
            Self::Overseerr | Self::Jellyseerr | Self::Seerr => Domain::Requests,
            Self::Maintainerr => Domain::Retention,
            Self::Plex => Domain::Plex,
            Self::Dispatcharr => Domain::LiveTv,
            Self::Qbittorrent | Self::Transmission | Self::Sabnzbd | Self::Nzbget => {
                Domain::Transfers
            }
            Self::Jellyfin | Self::Whisparr | Self::Kapowarr | Self::Tautulli | Self::Recyclarr => {
                return None
            }
        })
    }

    pub fn disposition(self) -> &'static str {
        match self {
            Self::Qbittorrent
            | Self::Transmission
            | Self::Sabnzbd
            | Self::Nzbget
            | Self::Plex
            | Self::Jellyfin => "adapter",
            _ if self.recommended_modules().is_empty() || self.cutover_domain().is_none() => {
                "unsupported"
            }
            _ => "candidate",
        }
    }
}

pub(crate) fn inventory_count(report: &DiscoveryReport, app: &DiscoveredApp) -> Option<usize> {
    let count = |key: &str| usize::try_from(app.metadata.get(key)?.as_u64()?).ok();
    let data = &report.ecosystem;
    // An empty harvested vector cannot distinguish a failed read from a real zero.
    let observed = |n: usize| (n > 0).then_some(n);
    match app.kind {
        Kind::Sonarr => count("db_series_count"),
        Kind::Radarr => count("db_movies_count"),
        Kind::Lidarr => count("db_artists_count"),
        Kind::Readarr | Kind::Chaptarr => count("db_books_count"),
        Kind::Overseerr | Kind::Jellyseerr | Kind::Seerr => count("db_requests_count"),
        Kind::Prowlarr | Kind::Jackett => observed(
            data.indexers
                .iter()
                .filter(|i| i.source_app_id == app.id)
                .count(),
        ),
        Kind::Autobrr => observed(
            data.irc_networks
                .iter()
                .filter(|i| i.source_app_id == app.id)
                .count(),
        ),
        Kind::Maintainerr => observed(
            data.retention_rules
                .iter()
                .filter(|i| i.source_app_id == app.id)
                .count(),
        ),
        Kind::Dispatcharr => observed(
            data.livetv_channels
                .iter()
                .filter(|i| i.source_app_id == app.id)
                .count(),
        ),
        Kind::CrossSeed => observed(app.root_folders.len()),
        Kind::Bazarr => count("subtitle_languages_count"),
        _ => None,
    }
}

/// These checks are shared by preview, parity and apply. Never trust the module
/// list in an old session, or infer ownership from aggregate catalog counts.
pub(crate) fn join_url_base(raw_url: &str, url_base: Option<&str>) -> String {
    let base_trimmed = raw_url.trim().trim_end_matches('/');
    let Some(ub) = url_base
        .map(str::trim)
        .map(|s| s.trim_matches('/'))
        .filter(|s| !s.is_empty())
    else {
        return base_trimmed.to_string();
    };
    let suffix = format!("/{ub}");
    if let Ok(mut parsed) = url::Url::parse(base_trimmed) {
        let p = parsed.path().trim_end_matches('/');
        if p == suffix || p.ends_with(&suffix) {
            return base_trimmed.to_string();
        }
        let combined = format!("{p}{suffix}");
        parsed.set_path(&combined);
        return parsed.as_str().trim_end_matches('/').to_string();
    }
    if base_trimmed == suffix || base_trimmed.ends_with(&suffix) {
        base_trimmed.to_string()
    } else {
        format!("{base_trimmed}{suffix}")
    }
}

pub(crate) fn instance_blockers_with_graph(
    report: &DiscoveryReport,
    app: &DiscoveredApp,
    resource_graph: &crate::fence::ProtectedResourceGraph,
) -> Vec<String> {
    let mut reasons = Vec::new();
    if report
        .ecosystem
        .preserved_download_clients
        .iter()
        .any(|source| source.unresolved_for(app))
    {
        reasons.push("unsupported download client requires the existing service".into());
    }
    match app.kind.disposition() {
        "unsupported" => reasons.push("no supported cutover domain".into()),
        "adapter" => reasons.push("external service remains required by the adapter".into()),
        _ => {
            match inventory_count(report, app) {
                None => reasons.push("instance inventory is unknown".into()),
                Some(0) => {
                    reasons.push("empty inventory needs independent lifecycle evidence".into())
                }
                Some(_) => {}
            }
            if matches!(app.kind, Kind::Sonarr | Kind::Radarr) && app.root_folders.is_empty() {
                reasons.push("library root is missing".into());
            }
            // Client tables are harvested only from Servarr databases. These
            // engines also hand releases to a torrent client, so absent
            // evidence cannot show that no external client is retained.
            if matches!(app.kind, Kind::Autobrr | Kind::CrossSeed) {
                reasons.push("torrent client route is not inventoried".into());
            }
            if report
                .apps
                .iter()
                .filter(|other| other.kind.cutover_domain() == app.kind.cutover_domain())
                .count()
                > 1
            {
                reasons.push("multiple instances need an instance-scoped plan".into());
            }
        }
    }
    if report.unresolved_secrets.iter().any(|s| s.app_id == app.id) {
        reasons.push("required credentials are unresolved".into());
    }
    for conflict in resource_graph
        .conflicts
        .iter()
        .filter(|c| c.app_id == app.id)
    {
        if !reasons.iter().any(|r| r == &conflict.reason) {
            reasons.push(conflict.reason.clone());
        }
    }
    reasons
}

pub(crate) fn instance_blockers(report: &DiscoveryReport, app: &DiscoveredApp) -> Vec<String> {
    let resource_graph =
        crate::fence::collect_protected_resources(report, &crate::types::TopologyReport::default());
    instance_blockers_with_graph(report, app, &resource_graph)
}

#[derive(Debug, Serialize)]
pub struct InstanceCapability {
    pub app_id: String,
    pub kind: &'static str,
    pub domain: Option<&'static str>,
    pub disposition: &'static str,
    pub dependencies: Vec<&'static str>,
    pub compiled: bool,
    pub enabled: bool,
    pub configured: bool,
    pub reachable: bool,
    /// Write policy at this specific route. None means the policy is unknown.
    pub writable: Option<bool>,
    pub verified: bool,
    pub observed_at: DateTime<Utc>,
    pub age_seconds: i64,
    pub inventory_count: Option<usize>,
    pub blockers: Vec<String>,
}

fn normalized_effective_url(raw_url: &str, url_base: Option<&str>) -> Option<String> {
    let mut parsed = url::Url::parse(raw_url.trim()).ok()?;
    if !matches!(parsed.scheme(), "http" | "https")
        || !parsed.has_host()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return None;
    }
    if let Some(base) = url_base.map(str::trim).filter(|b| !b.is_empty()) {
        if base.contains(['?', '#']) || base.chars().any(char::is_control) {
            return None;
        }
        let base_trimmed = base.trim_matches('/');
        if !base_trimmed.is_empty() {
            let prefix = parsed.path().trim_end_matches('/');
            let suffix = format!("/{base_trimmed}");
            if prefix != suffix && !prefix.ends_with(&suffix) {
                let combined = format!("{prefix}{suffix}");
                parsed.set_path(&combined);
            }
        }
    }
    Some(parsed.as_str().trim_end_matches('/').to_string())
}

fn has_resolved_secret(secret: &monarr_core::SecretString) -> bool {
    let raw = secret.expose_secret().trim();
    !(raw.is_empty()
        || raw == "[REDACTED]"
        || raw.starts_with("VAULT:")
        || (raw.starts_with("${secret:") && raw.ends_with('}')))
}

fn transmission_credentials_ready(c: &monarr_core::config::TransmissionConfig) -> bool {
    let has_user = c.username.as_deref().is_some_and(|u| !u.trim().is_empty());
    match c.password.as_ref() {
        Some(pw) => has_resolved_secret(pw),
        None => !has_user,
    }
}

pub fn instance_capabilities(
    report: &DiscoveryReport,
    modules: &[ModuleDescriptor],
    cfg: &MonarrConfig,
) -> Vec<InstanceCapability> {
    let age_seconds = (Utc::now() - report.discovered_at).num_seconds().max(0);
    let resource_graph =
        crate::fence::collect_protected_resources(report, &crate::types::TopologyReport::default());
    let default_media = monarr_core::config::MediaConfig::default();
    let default_crossseed = monarr_core::config::CrossSeedConfig::default();
    report
        .apps
        .iter()
        .map(|app| {
            let deps = app.kind.recommended_modules();
            let compiled = !deps.is_empty()
                && deps
                    .iter()
                    .all(|id| modules.iter().any(|m| m.id == *id && m.compiled));
            let enabled = compiled
                && deps
                    .iter()
                    .all(|id| modules.iter().any(|m| m.id == *id && m.enabled));
            let app_url = app
                .url
                .as_deref()
                .and_then(|u| normalized_effective_url(u, app.url_base.as_deref()));
            let matches_url = |url: &str| {
                app_url.as_ref().is_some_and(|expected| {
                    normalized_effective_url(url, None).as_ref() == Some(expected)
                })
            };
            let policy = match app.kind {
                Kind::Qbittorrent => cfg
                    .clients
                    .qbittorrent
                    .iter()
                    .chain(&cfg.clients.qbittorrent_instances)
                    .find(|c| {
                        c.id.as_deref().unwrap_or("qbittorrent") == app.id && matches_url(&c.url)
                    })
                    .map(|c| !c.read_only),
                Kind::Transmission => cfg
                    .clients
                    .transmission_configs()
                    .find(|(id, c)| *id == app.id && matches_url(&c.url))
                    .map(|(_, c)| {
                        !c.read_only
                            && transmission_credentials_ready(c)
                            && !report.unresolved_secrets.iter().any(|s| s.app_id == app.id)
                    }),
                _ => None,
            };
            let configured = policy.is_some()
                || (app.kind == Kind::Plex
                    && cfg.plex.enabled
                    && cfg.plex.url.as_deref().is_some_and(matches_url))
                || (app.kind == Kind::Sonarr
                    && !cfg.media.tv_root.as_os_str().is_empty()
                    && cfg.media.tv_root != default_media.tv_root)
                || (app.kind == Kind::Radarr
                    && !cfg.media.movie_root.as_os_str().is_empty()
                    && cfg.media.movie_root != default_media.movie_root)
                || (app.kind == Kind::Autobrr && !cfg.racer.irc_networks.is_empty())
                || (app.kind == Kind::CrossSeed
                    && (!cfg.crossseed.data_dirs.is_empty()
                        || (!cfg.crossseed.link_dir.as_os_str().is_empty()
                            && cfg.crossseed.link_dir != default_crossseed.link_dir)))
                || (matches!(app.kind, Kind::Sabnzbd | Kind::Nzbget)
                    && !cfg.usenet.servers.is_empty())
                || (app.kind == Kind::Jellyfin && cfg.mediaserver.enable_jellyfin_compat)
                || (!matches!(app.kind, Kind::Sonarr | Kind::Radarr)
                    && cfg.arr_sync.iter().any(|s| {
                        s.id == app.id
                            && Some(s.kind) == app.kind.to_arr_app_kind()
                            && s.enabled
                            && matches_url(&s.url)
                    }));
            let mut blockers = instance_blockers_with_graph(report, app, &resource_graph);
            if !compiled && !deps.is_empty() {
                blockers.push("required module missing from this build".into());
            } else if compiled && !enabled {
                blockers.push("required module disabled".into());
            }
            if !configured {
                blockers.push("no matching configured source".into());
            }
            if !app.reachable && !crate::discover::is_retired_probe_kind(app.kind) {
                blockers.push("reachability unconfirmed at discovery".into());
            }
            blockers.push("downstream consumers and retirement remain unverified".into());
            blockers.push(
                "module toggle or readiness score alone cannot prove exclusive writer ownership"
                    .into(),
            );
            InstanceCapability {
                app_id: app.id.clone(),
                kind: app.kind.as_str(),
                domain: app.kind.cutover_domain().as_ref().map(Domain::as_str),
                disposition: app.kind.disposition(),
                dependencies: deps.iter().map(ModuleId::as_str).collect(),
                compiled,
                enabled,
                configured,
                reachable: app.reachable,
                writable: policy
                    .map(|allow| allow && enabled && !cfg.general.lock_runtime_mutations),
                verified: false,
                observed_at: report.discovered_at,
                age_seconds,
                inventory_count: inventory_count(report, app),
                blockers,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cutover::{build_cutover_patch, build_cutover_patch_with_options};
    use crate::types::{
        AuthHarvestStatus, CutoverOptions, CutoverRequest, HarvestedIrcNetwork, MonarrLiveSnapshot,
        TopologyReport, UnresolvedSecretPrompt,
    };
    use std::path::PathBuf;

    fn app(kind: Kind, id: &str) -> DiscoveredApp {
        serde_json::from_value(serde_json::json!({
            "id": id, "kind": kind, "name": id, "family": kind.family(),
            "url": "http://127.0.0.1:9999", "reachable": true, "sources": [],
            "mounts": [], "root_folders": [], "download_dirs": [], "vault_slots": [],
            "auth_status": AuthHarvestStatus::HarvestedFromConfig, "notes": []
        }))
        .unwrap()
    }

    fn report(app: DiscoveredApp) -> DiscoveryReport {
        DiscoveryReport {
            discovered_at: Utc::now(),
            docker_available: false,
            docker_error: None,
            apps: vec![app],
            ecosystem: Default::default(),
            secrets_sealed_count: 0,
            unresolved_secrets: vec![],
            warnings: vec![],
        }
    }

    fn eligible_count(report: &DiscoveryReport) -> usize {
        let score = crate::parity::compute_parity_scorecard(
            report,
            &TopologyReport::default(),
            &MonarrLiveSnapshot::default(),
        );
        score
            .dimensions
            .iter()
            .find(|d| d.key == "instance_evidence")
            .expect("instance evidence dimension")
            .monarr_count
    }

    fn assert_held(report: &DiscoveryReport, domain: Domain, expected: &str) {
        let reasons = instance_blockers(report, &report.apps[0]);
        assert!(reasons.iter().any(|r| r.contains(expected)), "{reasons:?}");
        let req = CutoverRequest {
            domains: vec![domain],
            ..Default::default()
        };
        let cut = build_cutover_patch(report, &req);
        assert!(cut.domains.is_empty() && cut.stop_commands.is_empty());
        assert_eq!(cut.config_patch, serde_json::json!({}));
        assert!(cut.warnings.iter().any(|w| w.contains(expected)));
        let artifacts =
            crate::plan::build_transition_plan(report, &TopologyReport::default()).artifacts;
        assert!(artifacts.stop_commands.is_empty() && artifacts.caddy_snippet.is_empty());
        assert_eq!(eligible_count(report), 0);
    }

    /// P18-B negative fixtures. Each case starts from an instance that passes,
    /// so every blocker is attributable to the single changed fact.
    #[test]
    fn negative_eligibility_fixtures_hold_every_caller() {
        let mut sonarr = app(Kind::Sonarr, "sonarr");
        sonarr
            .metadata
            .insert("db_series_count".into(), serde_json::json!(3));
        sonarr.root_folders.push(PathBuf::from("/synthetic/tv"));
        let base = report(sonarr.clone());
        assert!(instance_blockers(&base, &sonarr).is_empty());
        let tv = CutoverRequest {
            domains: vec![Domain::Tv],
            ..Default::default()
        };
        assert_eq!(build_cutover_patch(&base, &tv).domains, [Domain::Tv]);
        assert_eq!(eligible_count(&base), 1);

        // Empty and unreadable inventory.
        let mut empty = base.clone();
        empty.apps[0]
            .metadata
            .insert("db_series_count".into(), serde_json::json!(0));
        assert_held(&empty, Domain::Tv, "empty inventory");
        let mut unknown = base.clone();
        unknown.apps[0].metadata.clear();
        assert_held(&unknown, Domain::Tv, "inventory is unknown");

        // Unresolved credential dependency.
        let mut secret = base.clone();
        secret.unresolved_secrets.push(UnresolvedSecretPrompt {
            vault_key: "arr_sync.sonarr.api_key".into(),
            app_id: "sonarr".into(),
            app_name: "sonarr".into(),
            app_kind: Kind::Sonarr,
            field: "api_key".into(),
            reason: "synthetic".into(),
        });
        assert_held(&secret, Domain::Tv, "credentials are unresolved");

        // Retained external client, enabled or with an unreadable enable flag.
        for enabled in [Some(true), None] {
            let mut retained = base.clone();
            let row = crate::client_inventory::servarr_client(&sonarr, 7, "Deluge", enabled)
                .expect_err("unsupported engine is preserved");
            retained.ecosystem.preserved_download_clients.push(row);
            assert_held(&retained, Domain::Tv, "unsupported download client");
        }

        // Module dependency absent from the build or disabled at runtime.
        let absent = build_cutover_patch_with_options(
            &base,
            &tv,
            &CutoverOptions {
                compiled_modules: Some(vec![ModuleId::Web]),
            },
        );
        assert!(absent.domains.is_empty() && absent.stop_commands.is_empty());
        assert_eq!(absent.config_patch, serde_json::json!({}));
        let disabled = ModuleDescriptor {
            id: ModuleId::MediaTv,
            display_name: "tv".into(),
            description: String::new(),
            compiled: true,
            enabled: false,
            state: monarr_core::ModuleState::Disabled,
            last_error: None,
        };
        let rows = instance_capabilities(&base, &[disabled], &MonarrConfig::default());
        assert!(!rows[0].enabled && !rows[0].verified);
        assert!(rows[0]
            .blockers
            .iter()
            .any(|b| b == "required module disabled"));

        // Regression. These engines dispatch to a torrent client that discovery
        // never records, so non-empty inventory alone previously passed.
        let mut seed = app(Kind::CrossSeed, "cross-seed");
        seed.root_folders.push(PathBuf::from("/synthetic/links"));
        assert_held(&report(seed), Domain::CrossSeed, "torrent client route");
        let mut racer = report(app(Kind::Autobrr, "autobrr"));
        racer.ecosystem.irc_networks.push(HarvestedIrcNetwork {
            source_app_id: "autobrr".into(),
            name: "synthetic".into(),
            server: "irc.invalid".into(),
            port: 6697,
            tls: true,
            nick: "synthetic".into(),
            sasl_username: None,
            channels: vec![],
            enabled: true,
            nickserv_password_slot: None,
            sasl_password_slot: None,
        });
        assert_eq!(inventory_count(&racer, &racer.apps[0]), Some(1));
        assert_held(&racer, Domain::Racer, "torrent client route");
    }

    fn module_descriptor(
        id: ModuleId,
        display_name: &str,
        compiled: bool,
        enabled: bool,
    ) -> ModuleDescriptor {
        ModuleDescriptor {
            id,
            display_name: display_name.into(),
            description: String::new(),
            compiled,
            enabled,
            state: if enabled {
                monarr_core::ModuleState::Running
            } else {
                monarr_core::ModuleState::Disabled
            },
            last_error: None,
        }
    }

    fn transmission_modules(bt_enabled: bool, guardian_enabled: bool) -> Vec<ModuleDescriptor> {
        vec![
            module_descriptor(ModuleId::BtExternal, "bt_external", true, bt_enabled),
            module_descriptor(ModuleId::Guardian, "guardian", true, guardian_enabled),
        ]
    }

    fn transmission_app(id: &str, url: &str, url_base: Option<&str>) -> DiscoveredApp {
        let mut tr = app(Kind::Transmission, id);
        tr.url = Some(url.into());
        tr.url_base = url_base.map(str::to_owned);
        tr
    }

    fn transmission_cfg(
        url: &str,
        username: Option<&str>,
        password: Option<&str>,
        read_only: bool,
    ) -> monarr_core::config::TransmissionConfig {
        monarr_core::config::TransmissionConfig {
            url: url.into(),
            username: username.map(str::to_owned),
            password: password.map(monarr_core::SecretString::new),
            read_only,
            path_mappings: Vec::new(),
        }
    }

    #[test]
    fn transmission_instance_ownership_matches_exact_id_and_normalized_url() {
        let mut cfg = MonarrConfig::default();
        cfg.clients.transmission = Some(transmission_cfg(
            "http://localhost:9091/transmission/rpc",
            Some("rpc"),
            Some("secret-primary"),
            false,
        ));
        cfg.clients.transmission_instances = vec![
            monarr_core::config::NamedTransmissionConfig {
                id: "tr-north".into(),
                config: transmission_cfg(
                    "http://127.0.0.1:9092/transmission/rpc",
                    Some("north"),
                    Some("secret-north"),
                    false,
                ),
            },
            monarr_core::config::NamedTransmissionConfig {
                id: "tr-south".into(),
                config: transmission_cfg("http://127.0.0.1:9093/custom/rpc", None, None, false),
            },
        ];

        let rep = DiscoveryReport {
            discovered_at: Utc::now(),
            docker_available: false,
            docker_error: None,
            apps: vec![
                transmission_app(
                    "transmission",
                    "http://LOCALHOST:9091/",
                    Some("transmission/rpc/"),
                ),
                transmission_app("tr-north", "http://127.0.0.1:9092/transmission/rpc/", None),
                transmission_app("tr-south", "http://127.0.0.1:9093", Some("/custom/rpc")),
            ],
            ecosystem: Default::default(),
            secrets_sealed_count: 0,
            unresolved_secrets: vec![],
            warnings: vec![],
        };

        let caps = instance_capabilities(&rep, &transmission_modules(true, true), &cfg);
        assert_eq!(caps.len(), 3);
        for cap in &caps {
            assert!(cap.compiled && cap.enabled && cap.configured, "{cap:?}");
            assert_eq!(cap.writable, Some(true), "{cap:?}");
            assert!(!cap.verified, "adapter retirement must remain unverified");
            assert!(cap
                .blockers
                .iter()
                .any(|b| b == "external service remains required by the adapter"));
            assert!(cap
                .blockers
                .iter()
                .any(|b| b == "downstream consumers and retirement remain unverified"));
            assert!(!cap
                .blockers
                .iter()
                .any(|b| b == "no matching configured source"));
        }
    }

    #[test]
    fn transmission_wrong_id_wrong_path_and_same_url_sibling_do_not_match() {
        let mut cfg = MonarrConfig::default();
        cfg.clients.transmission = Some(transmission_cfg(
            "http://127.0.0.1:9091/transmission/rpc",
            None,
            None,
            false,
        ));
        cfg.clients.transmission_instances = vec![monarr_core::config::NamedTransmissionConfig {
            id: "tr-east".into(),
            config: transmission_cfg("http://127.0.0.1:9092/transmission/rpc", None, None, false),
        }];

        let rep = DiscoveryReport {
            discovered_at: Utc::now(),
            docker_available: false,
            docker_error: None,
            apps: vec![
                // Wrong ID for legacy singleton URL.
                transmission_app("tr-wrong", "http://127.0.0.1:9091/transmission/rpc", None),
                // Wrong path for legacy singleton ID.
                transmission_app("transmission", "http://127.0.0.1:9091", Some("/other/rpc")),
                // Exact named instance + same-URL sibling with a different ID.
                transmission_app("tr-east", "http://127.0.0.1:9092/transmission/rpc", None),
                transmission_app("tr-sibling", "http://127.0.0.1:9092/transmission/rpc", None),
            ],
            ecosystem: Default::default(),
            secrets_sealed_count: 0,
            unresolved_secrets: vec![],
            warnings: vec![],
        };

        let caps = instance_capabilities(&rep, &transmission_modules(true, true), &cfg);
        assert_eq!(caps.len(), 4);

        for idx in [0, 1, 3] {
            assert!(
                !caps[idx].configured,
                "unexpected match at {idx}: {:?}",
                caps[idx]
            );
            assert_eq!(caps[idx].writable, None);
            assert!(caps[idx]
                .blockers
                .iter()
                .any(|b| b == "no matching configured source"));
        }
        assert!(caps[2].configured);
        assert_eq!(caps[2].writable, Some(true));
    }

    #[test]
    fn transmission_read_only_missing_credentials_and_disabled_module_hold_writable() {
        let mut cfg = MonarrConfig::default();
        cfg.clients.transmission = Some(transmission_cfg(
            "http://127.0.0.1:9091/transmission/rpc",
            Some("rpc"),
            Some("secret-primary"),
            true,
        ));
        cfg.clients.transmission_instances = vec![
            monarr_core::config::NamedTransmissionConfig {
                id: "tr-unhydrated".into(),
                config: transmission_cfg(
                    "http://127.0.0.1:9092/transmission/rpc",
                    Some("rpc"),
                    Some("[REDACTED]"),
                    false,
                ),
            },
            monarr_core::config::NamedTransmissionConfig {
                id: "tr-writable".into(),
                config: transmission_cfg(
                    "http://127.0.0.1:9093/transmission/rpc",
                    Some("rpc"),
                    Some("secret-writable"),
                    false,
                ),
            },
        ];

        let rep = DiscoveryReport {
            discovered_at: Utc::now(),
            docker_available: false,
            docker_error: None,
            apps: vec![
                transmission_app(
                    "transmission",
                    "http://127.0.0.1:9091/transmission/rpc",
                    None,
                ),
                transmission_app(
                    "tr-unhydrated",
                    "http://127.0.0.1:9092/transmission/rpc",
                    None,
                ),
                transmission_app(
                    "tr-writable",
                    "http://127.0.0.1:9093/transmission/rpc",
                    None,
                ),
            ],
            ecosystem: Default::default(),
            secrets_sealed_count: 0,
            unresolved_secrets: vec![],
            warnings: vec![],
        };

        let enabled_caps = instance_capabilities(&rep, &transmission_modules(true, true), &cfg);
        assert!(enabled_caps[0].configured);
        assert_eq!(enabled_caps[0].writable, Some(false));
        assert!(enabled_caps[1].configured);
        assert_eq!(enabled_caps[1].writable, Some(false));
        assert!(enabled_caps[2].configured);
        assert_eq!(enabled_caps[2].writable, Some(true));

        for disabled_modules in [
            transmission_modules(false, true),
            transmission_modules(true, false),
        ] {
            let disabled_caps = instance_capabilities(&rep, &disabled_modules, &cfg);
            for cap in &disabled_caps {
                assert!(cap.compiled && !cap.enabled && cap.configured);
                assert_eq!(cap.writable, Some(false));
                assert!(!cap.verified);
                assert!(cap.blockers.iter().any(|b| b == "required module disabled"));
            }
        }

        for missing_modules in [
            vec![],
            vec![module_descriptor(
                ModuleId::BtExternal,
                "bt_external",
                true,
                true,
            )],
            vec![module_descriptor(
                ModuleId::Guardian,
                "guardian",
                true,
                true,
            )],
        ] {
            let missing_caps = instance_capabilities(&rep, &missing_modules, &cfg);
            for cap in &missing_caps {
                assert!(!cap.compiled && !cap.enabled && cap.configured);
                assert_eq!(cap.writable, Some(false));
                assert!(!cap.verified);
                assert!(cap
                    .blockers
                    .iter()
                    .any(|b| b == "required module missing from this build"));
            }
        }
    }

    #[test]
    fn legacy_usenet_queues_and_arr_sync_do_not_authorize_actions() {
        use monarr_core::config::{
            ArrAppKind, ArrSourceConfig, QbittorrentConfig, UsenetQueueConfig, UsenetQueueDriver,
        };

        let mut cfg = MonarrConfig::default();
        cfg.usenet.queues = vec![
            UsenetQueueConfig {
                id: "sabnzbd".into(),
                enabled: true,
                driver: UsenetQueueDriver::Sabnzbd,
                url: "http://127.0.0.1:8081".into(),
                read_only: false,
                ..Default::default()
            },
            UsenetQueueConfig {
                id: "nzbget".into(),
                enabled: true,
                driver: UsenetQueueDriver::Nzbget,
                url: "http://127.0.0.1:6789".into(),
                read_only: false,
                ..Default::default()
            },
        ];
        cfg.arr_sync = vec![
            ArrSourceConfig {
                id: "sonarr".into(),
                name: "sonarr".into(),
                kind: ArrAppKind::Sonarr,
                url: "http://127.0.0.1:8989".into(),
                api_key: monarr_core::SecretString::new("legacy-sonarr-key"),
                enabled: true,
                sync_indexers: true,
                sync_library: true,
            },
            ArrSourceConfig {
                id: "radarr".into(),
                name: "radarr".into(),
                kind: ArrAppKind::Radarr,
                url: "http://127.0.0.1:7878".into(),
                api_key: monarr_core::SecretString::new("legacy-radarr-key"),
                enabled: true,
                sync_indexers: true,
                sync_library: true,
            },
            ArrSourceConfig {
                id: "prowlarr".into(),
                name: "prowlarr".into(),
                kind: ArrAppKind::Prowlarr,
                url: "http://127.0.0.1:9696".into(),
                api_key: monarr_core::SecretString::new("prowlarr-key"),
                enabled: true,
                sync_indexers: true,
                sync_library: true,
            },
        ];
        cfg.clients.qbittorrent = Some(QbittorrentConfig {
            url: "http://127.0.0.1:8080".into(),
            read_only: false,
            ..Default::default()
        });
        cfg.clients.transmission = Some(transmission_cfg(
            "http://127.0.0.1:9091/transmission/rpc",
            None,
            None,
            false,
        ));

        let with_url = |kind: Kind, id: &str, url: &str| {
            let mut a = app(kind, id);
            a.url = Some(url.into());
            a
        };
        let mut sonarr = with_url(Kind::Sonarr, "sonarr", "http://127.0.0.1:8989");
        sonarr
            .metadata
            .insert("db_series_count".into(), serde_json::json!(3));
        sonarr.root_folders.push(PathBuf::from("/synthetic/tv"));
        let mut radarr = with_url(Kind::Radarr, "radarr", "http://127.0.0.1:7878");
        radarr
            .metadata
            .insert("db_movies_count".into(), serde_json::json!(3));
        radarr.root_folders.push(PathBuf::from("/synthetic/movies"));

        let rep = DiscoveryReport {
            discovered_at: Utc::now(),
            docker_available: false,
            docker_error: None,
            apps: vec![
                with_url(Kind::Sabnzbd, "sabnzbd", "http://127.0.0.1:8081"),
                with_url(Kind::Nzbget, "nzbget", "http://127.0.0.1:6789"),
                sonarr,
                radarr,
                with_url(Kind::Prowlarr, "prowlarr", "http://127.0.0.1:9696"),
                with_url(Kind::Qbittorrent, "qbittorrent", "http://127.0.0.1:8080"),
                transmission_app(
                    "transmission",
                    "http://127.0.0.1:9091/transmission/rpc",
                    None,
                ),
            ],
            ecosystem: Default::default(),
            secrets_sealed_count: 0,
            unresolved_secrets: vec![],
            warnings: vec![],
        };

        let modules = vec![
            module_descriptor(ModuleId::Usenet, "usenet", true, true),
            module_descriptor(ModuleId::MediaTv, "media-tv", true, true),
            module_descriptor(ModuleId::MediaMovies, "media-movies", true, true),
            module_descriptor(ModuleId::Indexers, "indexers", true, true),
            module_descriptor(ModuleId::BtExternal, "bt_external", true, true),
            module_descriptor(ModuleId::Guardian, "guardian", true, true),
        ];

        let caps = instance_capabilities(&rep, &modules, &cfg);
        assert_eq!(caps.len(), 7);

        for id in ["sabnzbd", "nzbget", "sonarr", "radarr"] {
            let cap = caps.iter().find(|c| c.app_id == id).expect(id);
            assert!(
                !cap.configured,
                "legacy {id} must not be configured: {cap:?}"
            );
            assert_eq!(
                cap.writable, None,
                "legacy {id} must not be writable: {cap:?}"
            );
            assert!(!cap.verified, "legacy {id} must not be verified: {cap:?}");
            assert!(cap
                .blockers
                .iter()
                .any(|b| b == "no matching configured source"));
            assert!(cap
                .blockers
                .iter()
                .any(|b| b == "downstream consumers and retirement remain unverified"));
        }

        let prowlarr = caps.iter().find(|c| c.app_id == "prowlarr").unwrap();
        assert!(prowlarr.configured);
        assert_eq!(prowlarr.writable, None);
        assert!(!prowlarr.verified);

        for id in ["qbittorrent", "transmission"] {
            let cap = caps.iter().find(|c| c.app_id == id).expect(id);
            assert!(cap.configured, "{id} should remain configured: {cap:?}");
            assert_eq!(
                cap.writable,
                Some(true),
                "{id} should remain writable: {cap:?}"
            );
            assert!(!cap.verified);
        }
    }
}

#[cfg(test)]
mod ownership_tests;
