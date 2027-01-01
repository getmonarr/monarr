#[allow(unused_imports)]
use super::*;

#[cfg(all(unix, feature = "archive", feature = "media-library"))]
pub(super) mod torrent_archive;

#[cfg(all(any(target_os = "linux", all(test, unix)), feature = "media-subtitles"))]
mod subtitle_recovery;

#[cfg(all(not(all(unix, feature = "archive")), feature = "media-library"))]
struct MissingArchiveCapabilityProcessor;

#[cfg(all(not(all(unix, feature = "archive")), feature = "media-library"))]
#[async_trait]
impl monarr_media::TorrentArchiveProcessor for MissingArchiveCapabilityProcessor {
    async fn extract(
        &self,
        _binding_id: &str,
        _attempt: &monarr_core::TransferAttemptRef,
        _info: &monarr_core::TransferInfo,
    ) -> Result<Vec<monarr_core::TransferFile>> {
        Err(MonarrError::Policy(
            crate::runtime::missing_archive_capability_reason().into(),
        ))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RuntimeBuildMode {
    Inspect,
    Cli,
    Serve,
    LocalSecrets,
}

const RETIRED_CLIENT_BACKEND_MIGRATION_ERR: &str = "retired usenet backend alias in persisted client routing/default configuration is no longer supported; review migration and configure an explicit native 'usenet' or torrent backend";
const RETIRED_USENET_QUEUES_MIGRATION_ERR: &str = "enabled legacy [[usenet.queues]] entries in persisted runtime:config_overlay are no longer supported; disable or remove them, run offline migration, and configure native [usenet] with [[usenet.servers]]";
const RETIRED_USENET_DEFAULT_INSTANCE_MIGRATION_ERR: &str = "invalid usenet.default_instance in persisted runtime:config_overlay: only native \"usenet\" is supported; run offline migration and configure native [usenet] with [[usenet.servers]]";

fn contains_retired_usenet_tracker_route(val: &Value) -> bool {
    val.as_object().is_some_and(|routes| {
        routes.values().any(|entry| {
            entry
                .as_str()
                .is_some_and(monarr_core::TransferBackendKind::is_retired_usenet_alias)
        })
    })
}

#[cfg(any(
    test,
    all(
        feature = "racer",
        any(
            feature = "bt-external",
            feature = "usenet",
            feature = "crossseed",
            feature = "guardian",
            feature = "media-library"
        )
    )
))]
fn canonical_tracker_domain(tracker_key: &str) -> String {
    let trimmed = tracker_key.trim().to_ascii_lowercase();
    let domain = match trimmed.as_str() {
        "btn" | "broadcasthenet" => "broadcasthe.net",
        "ptp" | "passthepopcorn" => "passthepopcorn.me",
        "hdb" | "hdbits" => "hdbits.org",
        "bhd" | "beyondhd" => "beyond-hd.me",
        "blu" | "blutopia" => "blutopia.cc",
        "aither" => "aither.cc",
        "fl" | "filelist" => "filelist.io",
        "tl" | "torrentleech" => "torrentleech.org",
        "ipt" | "iptorrents" => "iptorrents.com",
        "hdt" | "hd-torrents" => "hd-torrents.org",
        "red" | "redacted" => "redacted.sh",
        "ops" | "orpheus" => "orpheus.network",
        "ab" | "animebytes" => "animebytes.tv",
        "mtv" | "morethantv" => "morethantv.me",
        "ant" | "anthelion" => "anthelion.me",
        "kg" | "karagarga" => "karagarga.in",
        "cg" | "cinemageddon" => "cinemageddon.net",
        "ggn" | "gazellegames" => "gazellegames.net",
        "mam" | "myanonamouse" => "myanonamouse.net",
        "ar" | "alpharatio" => "alpharatio.cc",
        "uhdb" | "uhdbits" => "uhdbits.org",
        "bib" | "bibliotik" => "bibliotik.me",
        "nbl" | "nebulance" => "nebulance.io",
        "lst" => "lst.gg",
        "oe" | "onlyencodes" => "onlyencodes.cc",
        _ => return trimmed,
    };
    domain.to_string()
}

fn validate_persisted_runtime_overlay(overlay: &Value, base: &MonarrConfig) -> Result<()> {
    if let Some(clients) = overlay.get("clients").and_then(Value::as_object) {
        if clients
            .get("default_backend")
            .and_then(Value::as_str)
            .is_some_and(monarr_core::TransferBackendKind::is_retired_usenet_alias)
        {
            return Err(MonarrError::Config(
                RETIRED_CLIENT_BACKEND_MIGRATION_ERR.to_string(),
            ));
        }
        if clients
            .get("tracker_routes")
            .is_some_and(contains_retired_usenet_tracker_route)
        {
            return Err(MonarrError::Config(
                RETIRED_CLIENT_BACKEND_MIGRATION_ERR.to_string(),
            ));
        }
    }

    let usenet_enabled = overlay
        .get("modules")
        .and_then(|m| m.get("usenet").or_else(|| m.get("nzb")))
        .and_then(Value::as_bool)
        .unwrap_or_else(|| base.modules.is_enabled(ModuleId::Usenet));

    if let Some(usenet) = overlay.get("usenet").and_then(Value::as_object) {
        if usenet
            .get("queues")
            .and_then(Value::as_array)
            .is_some_and(|queues| {
                queues
                    .iter()
                    .any(|q| q.get("enabled").and_then(Value::as_bool) == Some(true))
            })
        {
            return Err(MonarrError::Config(
                RETIRED_USENET_QUEUES_MIGRATION_ERR.to_string(),
            ));
        }
        if let Some(instance) = usenet.get("default_instance").and_then(Value::as_str) {
            let trimmed = instance.trim();
            if (usenet_enabled && (trimmed.is_empty() || !trimmed.eq_ignore_ascii_case("usenet")))
                || monarr_core::TransferBackendKind::is_retired_usenet_alias(trimmed)
            {
                return Err(MonarrError::Config(
                    RETIRED_USENET_DEFAULT_INSTANCE_MIGRATION_ERR.to_string(),
                ));
            }
        }
    }

    Ok(())
}

fn apply_overlay_field_level_fail_closed(
    cfg: &mut MonarrConfig,
    prepared: &Value,
    original_err: &MonarrError,
) -> Result<()> {
    let Some(obj) = prepared.as_object() else {
        return Err(MonarrError::Config(format!(
            "persisted runtime:config_overlay is malformed ({original_err}); refusing fail-open boot"
        )));
    };
    let mut failed_sections: Vec<String> = Vec::new();
    let mut safety_section_failed = false;
    for (section, section_val) in obj {
        let mut single = serde_json::Map::new();
        single.insert(section.clone(), section_val.clone());
        let patch = Value::Object(single);
        if let Err(err) = cfg.apply_json_patch(&patch) {
            if let Some(sub_obj) = section_val.as_object() {
                let mut any_sub_failed = false;
                for (k, v) in sub_obj {
                    let mut inner = serde_json::Map::new();
                    inner.insert(k.clone(), v.clone());
                    let mut wrap = serde_json::Map::new();
                    wrap.insert(section.clone(), Value::Object(inner));
                    if let Err(sub_err) = cfg.apply_json_patch(&Value::Object(wrap)) {
                        any_sub_failed = true;
                        failed_sections.push(format!("{section}.{k} ({sub_err})"));
                    }
                }
                if !any_sub_failed {
                    continue;
                }
            } else {
                failed_sections.push(format!("{section} ({err})"));
            }
            if matches!(
                section.as_str(),
                "general" | "guardian" | "racer" | "storage" | "usenet" | "modules"
            ) {
                safety_section_failed = true;
            }
        }
    }
    if obj
        .get("general")
        .and_then(|g| g.get("lock_runtime_mutations"))
        .and_then(Value::as_bool)
        == Some(true)
    {
        cfg.general.lock_runtime_mutations = true;
    }
    if obj
        .get("guardian")
        .and_then(|g| g.get("dry_run"))
        .and_then(Value::as_bool)
        == Some(true)
    {
        cfg.guardian.dry_run = true;
    }
    if obj
        .get("racer")
        .and_then(|r| r.get("listen_only"))
        .and_then(Value::as_bool)
        == Some(true)
    {
        cfg.racer.listen_only = true;
    }
    if safety_section_failed {
        cfg.general.lock_runtime_mutations = true;
        cfg.guardian.dry_run = true;
        cfg.racer.listen_only = true;
    }
    if !failed_sections.is_empty() {
        warn!(
            original_error = %original_err,
            failed_fields = %failed_sections.join(", "),
            locked_safe_mode = safety_section_failed,
            "partially applied persisted runtime:config_overlay; skipped invalid field(s) fail-closed"
        );
    }
    Ok(())
}

impl MonarrRuntime {
    pub async fn build(cfg: MonarrConfig) -> Result<Arc<Self>> {
        Self::build_inner(cfg, RuntimeBuildMode::Cli, None).await
    }

    /// Validate the normal configuration and register its modules without
    /// starting schedulers, claiming work or warming remote providers.
    pub async fn build_for_inspection(cfg: MonarrConfig) -> Result<Arc<Self>> {
        Self::build_inner(cfg, RuntimeBuildMode::Inspect, None).await
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub async fn build_for_serve(cfg: MonarrConfig) -> Result<Arc<Self>> {
        Self::build_inner(cfg, RuntimeBuildMode::Serve, None).await
    }

    pub async fn build_for_serve_with_bind(
        cfg: MonarrConfig,
        bind_override: Option<String>,
    ) -> Result<Arc<Self>> {
        Self::build_inner(cfg, RuntimeBuildMode::Serve, bind_override).await
    }

    pub async fn build_for_local_secrets(cfg: MonarrConfig) -> Result<Arc<Self>> {
        Self::build_inner(cfg, RuntimeBuildMode::LocalSecrets, None).await
    }

    async fn build_inner(
        mut cfg: MonarrConfig,
        mode: RuntimeBuildMode,
        bind_override: Option<String>,
    ) -> Result<Arc<Self>> {
        let serving = mode == RuntimeBuildMode::Serve;
        let cli_or_serve = matches!(mode, RuntimeBuildMode::Cli | RuntimeBuildMode::Serve);
        let background = matches!(mode, RuntimeBuildMode::Serve);
        let local_secrets = mode == RuntimeBuildMode::LocalSecrets;
        cfg.rebase_default_data_paths();
        cfg.web.validate_builtin_diagnosis()?;
        if !local_secrets && cfg.modules.is_enabled(ModuleId::Usenet) {
            cfg.usenet.validate_native_only()?;
        }
        let db_path = cfg.resolved_db_path();
        // A catalog, WAL, vault or control socket cannot live in an enrolled
        // payload tree. Check before opening SQLite or provisioning any files.
        monarr_storage::payload::guard_legacy_path(&cfg.general.data_dir)?;
        monarr_storage::payload::guard_legacy_path(&db_path)?;
        let db = Database::open(&db_path)?;
        // No scheduler, CLI write or background recovery may resume under a
        // different (or missing) movie owner after a restart.
        if cli_or_serve {
            db.enroll_movie_owner().await?;
            #[cfg(feature = "bt-external")]
            {
                let plan = monarr_clients::retained::current()?;
                // No acceptance receipt is synthesized. The existing database
                // protections and the pinned client-side veto must agree.
                db.with_conn(move |conn| {
                    let tx = conn
                        .transaction()
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    super::retained::verify_bindings(&tx, plan)
                })
                .await?;
            }
        }
        let telemetry_db = monarr_db::TelemetryDb::open_sibling(&db_path)?;
        let key_file_env = std::env::var("MONARR_VAULT_KEY_FILE").ok();
        let key_env = std::env::var("MONARR_VAULT_KEY").ok();
        let (vault, vault_key_source) = init_persistent_vault(
            &cfg.general.data_dir,
            key_file_env.as_deref(),
            key_env.as_deref(),
        )?;
        let original_usenet_servers = cfg.usenet.servers.clone();
        let mut web_token_startup_override =
            crate::transition::web_token_has_startup_override(&cfg.web.auth_token);
        if serving {
            validate_inbound_auth_vault_placeholders(&db, &vault, &cfg).await?;
        }
        resolve_config_vault_placeholders(&db, &vault, &mut cfg).await;
        let mut base_config = cfg.clone();
        base_config.usenet.servers = original_usenet_servers;
        if let Ok(Some(val)) = db.get_kv("plex:runtime_config").await {
            if let Ok(saved) = serde_json::from_value::<serde_json::Value>(val) {
                if cfg.plex.url.is_none() {
                    cfg.plex.url = saved
                        .get("url")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned);
                }
                if cfg.plex.machine_id.is_none() {
                    cfg.plex.machine_id = saved
                        .get("machine_id")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned);
                }
                if let Some(en) = saved.get("enabled").and_then(Value::as_bool) {
                    cfg.plex.enabled = en;
                }
                if let Some(am) = saved.get("artwork_mode").and_then(Value::as_str) {
                    cfg.plex.artwork_mode = am.to_string();
                }
                if let Some(dm) = saved
                    .get("defer_maintenance_during_streams")
                    .and_then(Value::as_bool)
                {
                    cfg.plex.defer_maintenance_during_streams = dm;
                }
                if let Some(pms) = saved.get("path_mappings") {
                    if let Ok(maps) =
                        serde_json::from_value::<Vec<monarr_core::PlexPathMapping>>(pms.clone())
                    {
                        if cfg.plex.path_mappings.is_empty() {
                            cfg.plex.path_mappings = maps;
                        }
                    }
                }
                if let Some(secs) = saved.get("sections") {
                    if let Ok(s) = serde_json::from_value::<Vec<u32>>(secs.clone()) {
                        if cfg.plex.sections.is_empty() {
                            cfg.plex.sections = s;
                        }
                    }
                }
            }
        }
        if let Some(val) = db.get_kv("runtime:config_overlay").await? {
            let prepared = prepare_overlay_for_apply(&val, &cfg);
            if !local_secrets {
                validate_persisted_runtime_overlay(&prepared, &cfg)?;
            }
            if let Err(e) = cfg.apply_json_patch(&prepared) {
                apply_overlay_field_level_fail_closed(&mut cfg, &prepared, &e)?;
            }
            if serving {
                validate_inbound_auth_vault_placeholders(&db, &vault, &cfg).await?;
            }
            if prepared
                .pointer("/web/auth_token")
                .is_some_and(|value| value.as_str() != Some("[REDACTED]"))
            {
                web_token_startup_override =
                    crate::transition::web_token_has_startup_override(&cfg.web.auth_token);
            }
            resolve_config_vault_placeholders(&db, &vault, &mut cfg).await;
        }
        if !local_secrets && cfg.modules.is_enabled(ModuleId::Usenet) {
            cfg.usenet.validate_native_only()?;
        }
        #[cfg(not(feature = "web"))]
        if serving && cfg.web.assistant_builtin_diagnosis {
            return Err(MonarrError::Policy(
                "web.assistant_builtin_diagnosis requires a Monarr build with the web feature"
                    .into(),
            ));
        }
        if let Some(ref addr) = bind_override {
            let trimmed = addr.trim();
            if !trimmed.is_empty() {
                cfg.web.bind_addr = trimmed.to_string();
            }
        }
        if serving {
            crate::transition::rehydrate_vault_secrets_for_serve(
                &db,
                &vault,
                &mut cfg,
                Some(&base_config.usenet.servers),
            )
            .await?;
            bridge_mediacenter_sidecar_defaults(&mut cfg.web);
            bridge_mediacenter_sidecar_defaults(&mut base_config.web);
        } else {
            crate::transition::rehydrate_vault_secrets_with_keys_and_base(
                &db,
                &vault,
                &mut cfg,
                None,
                Some(&base_config.usenet.servers),
            )
            .await;
        }
        #[cfg(feature = "web")]
        if cfg.modules.is_enabled(ModuleId::Web) {
            monarr_web::validate_mcp_path(&cfg.mcp.http_path)?;
        }
        #[cfg(feature = "web")]
        let web_listener = if serving && cfg.modules.is_enabled(ModuleId::Web) {
            let boot_data_dir = cfg.general.data_dir.clone();
            ensure_first_boot_auth_token(&db, &boot_data_dir, &mut cfg).await?;
            let has_enabled_admin = admin_sign_in_available(&db, &cfg).await?;
            monarr_web::validate_web_bind_security_with_users(&cfg.web, has_enabled_admin)?;
            let addr = &cfg.web.bind_addr;
            let listener = tokio::net::TcpListener::bind(addr).await.map_err(|err| {
                MonarrError::Config(format!("cannot bind web listener {addr}: {err}"))
            })?;
            Some(listener)
        } else {
            None
        };
        if serving {
            let fence_journal = db
                .get_kv(monarr_transition::WRITER_FENCE_JOURNAL_KV_KEY)
                .await
                .ok()
                .flatten()
                .and_then(|v| serde_json::from_value(v).ok());
            for warning in crate::transition::compute_unfenced_dual_writer_warnings(
                &cfg,
                fence_journal.as_ref(),
            ) {
                warn!(warning = %warning, "unfenced dual-writer media root overlap detected");
            }
        }
        if cfg.media.opensubtitles_api_key.is_none() {
            if let Ok(Some(blob)) = db
                .get_vault_secret_blob("media.opensubtitles_api_key")
                .await
            {
                if let Ok(secret) =
                    vault.open("media.opensubtitles_api_key", &blob.ciphertext, &blob.nonce)
                {
                    cfg.media.opensubtitles_api_key = Some(secret);
                }
            }
        }
        if cfg.plex.token.is_none() && cfg.media.plex_token.is_none() {
            if let Ok(Some(blob)) = db.get_vault_secret_blob("plex.token").await {
                if let Ok(secret) = vault.open("plex.token", &blob.ciphertext, &blob.nonce) {
                    cfg.plex.token = Some(secret);
                }
            }
        }
        if cfg.media.tmdb_api_key.is_none() {
            if let Ok(Some(blob)) = db.get_vault_secret_blob("media.tmdb_api_key").await {
                if let Ok(secret) = vault.open("media.tmdb_api_key", &blob.ciphertext, &blob.nonce)
                {
                    cfg.media.tmdb_api_key = Some(secret);
                }
            }
        }
        if cfg.media.tvdb_api_key.is_none() {
            if let Ok(Some(blob)) = db.get_vault_secret_blob("media.tvdb_api_key").await {
                if let Ok(secret) = vault.open("media.tvdb_api_key", &blob.ciphertext, &blob.nonce)
                {
                    cfg.media.tvdb_api_key = Some(secret);
                }
            }
        }
        if let Ok(Some(val)) = db.get_kv("clients:tracker_routes").await {
            if !local_secrets && contains_retired_usenet_tracker_route(&val) {
                return Err(MonarrError::Config(
                    RETIRED_CLIENT_BACKEND_MIGRATION_ERR.to_string(),
                ));
            }
            if let Ok(routes) = serde_json::from_value::<
                std::collections::BTreeMap<String, monarr_core::TransferBackendKind>,
            >(val)
            {
                cfg.clients.tracker_routes = routes;
            }
        }
        if let Ok(Some(val)) = db.get_kv("clients:default_backend").await {
            if !local_secrets
                && val
                    .as_str()
                    .is_some_and(monarr_core::TransferBackendKind::is_retired_usenet_alias)
            {
                return Err(MonarrError::Config(
                    RETIRED_CLIENT_BACKEND_MIGRATION_ERR.to_string(),
                ));
            }
            if let Ok(kind) = serde_json::from_value::<monarr_core::TransferBackendKind>(val) {
                cfg.clients.default_backend = kind;
            }
        }
        if let Ok(Some(val)) = db.get_kv("globe:home").await {
            if let Ok(home) = serde_json::from_value::<crate::globe::PersistedHomeAnchor>(val) {
                if home.lat.is_finite()
                    && home.lon.is_finite()
                    && (-90.0..=90.0).contains(&home.lat)
                    && (-180.0..=180.0).contains(&home.lon)
                {
                    cfg.globe.home_lat = Some(home.lat);
                    cfg.globe.home_lon = Some(home.lon);
                    if !home.label.trim().is_empty() {
                        cfg.globe.home_label = home.label;
                    }
                }
            }
        }
        if let Ok(Some(val)) = db.get_kv("globe:city_mmdb_path").await {
            if let Some(p) = val.as_str() {
                let pb = std::path::PathBuf::from(p);
                if pb.is_file() {
                    cfg.globe.geoip_city_mmdb = Some(pb);
                }
            }
        }
        if let Ok(Some(val)) = db.get_kv("globe:asn_mmdb_path").await {
            if let Some(p) = val.as_str() {
                let pb = std::path::PathBuf::from(p);
                if pb.is_file() {
                    cfg.globe.geoip_asn_mmdb = Some(pb);
                }
            }
        }
        match crate::email::load_email_config_from_db_with_vault(&db, &vault).await {
            Ok(Some(saved_email)) => {
                cfg.email = saved_email;
            }
            Ok(None) => {}
            Err(err) => {
                warn!(error = %err, "failed to load persisted email_config from database");
            }
        }
        match crate::email::load_irc_bridge_config_from_db_with_vault(&db, &vault).await {
            Ok(Some(saved_bridge)) => {
                cfg.racer.irc_bridge = saved_bridge;
            }
            Ok(None) => {}
            Err(err) => {
                warn!(error = %err, "failed to load persisted irc_email_bridge from database");
            }
        }
        base_config.globe = cfg.globe.clone();
        base_config.email = cfg.email.clone();
        base_config.racer.irc_bridge = cfg.racer.irc_bridge.clone();
        let storage = StorageEngine::new(db.clone());
        if background {
            match monarr_scoring::repair_canonical_scoring_rows(&db).await {
                Ok(rep)
                    if rep.repaired_profiles > 0
                        || rep.repaired_custom_formats > 0
                        || rep.pruned_legacy_kv > 0 =>
                {
                    tracing::info!(
                        repaired_profiles = rep.repaired_profiles,
                        repaired_custom_formats = rep.repaired_custom_formats,
                        pruned_legacy_kv = rep.pruned_legacy_kv,
                        "repaired canonical scoring rows at startup"
                    );
                }
                Ok(_) => {}
                Err(err) => {
                    warn!(error = %err, "failed repairing canonical scoring rows at startup");
                }
            }
        }
        let memory_budget = ContainerMemoryBudget::detect();
        let admission = SharedAdmissionController::new(&memory_budget);
        db.set_byte_verification_admission(Arc::new(admission.clone()));
        let http_pool = HttpClientPool::default();
        let events = EventBus::default();
        let root_cancel = CancellationToken::new();
        let core_cancel = CancellationToken::new();
        let mut core_tasks: Vec<(&'static str, tokio::task::JoinHandle<()>)> = Vec::new();
        let email_events = events.clone();
        let triage_events = events.clone();
        let defer_events = events.clone();
        let globe = crate::globe::GlobeService::init(&cfg);
        if background
            && cfg.globe.auto_detect_wan_home
            && (cfg.globe.home_lat.is_none() || cfg.globe.home_lon.is_none())
        {
            let globe_wan = globe.clone();
            let wan_cancel = core_cancel.child_token();
            let wan_handle = tokio::spawn(async move {
                tokio::select! {
                    _ = wan_cancel.cancelled() => {}
                    _ = globe_wan.detect_wan_home(true, false) => {}
                }
            });
            core_tasks.push(("globe_wan_detect", wan_handle));
        }
        let registry = ModuleRegistry::new(events.clone(), root_cancel.clone());
        #[allow(unused_variables)]
        let restart_policy = default_module_restart_policy();

        #[cfg(any(feature = "indexers", feature = "media-library"))]
        let indexers = {
            let indexer_arr_sources: Vec<monarr_core::config::ArrSourceConfig> = cfg
                .arr_sync
                .iter()
                .filter(|s| {
                    !matches!(
                        s.kind,
                        ArrAppKind::Sonarr | ArrAppKind::Radarr | ArrAppKind::Prowlarr
                    )
                })
                .cloned()
                .collect();
            let mut safe_indexers = Vec::with_capacity(cfg.indexers.len());
            for idx in &cfg.indexers {
                if idx.kind == monarr_core::config::IndexerKind::MonarrSwarm {
                    safe_indexers.push(idx.clone());
                    continue;
                }
                if let Err(err) = super::control_core::validate_indexer_target_url_for_bind(
                    &idx.url,
                    &idx.id,
                    &cfg.web.bind_addr,
                )
                .await
                {
                    warn!(
                        id = %idx.id,
                        error = %err,
                        "skipping TOML indexer targeting monarr listener"
                    );
                    continue;
                }
                safe_indexers.push(idx.clone());
            }
            #[cfg(all(feature = "indexers", feature = "swarm"))]
            if !local_secrets
                && cfg.modules.is_enabled(ModuleId::Swarm)
                && !cfg.indexers.iter().any(|i| {
                    i.kind == monarr_core::config::IndexerKind::MonarrSwarm
                        || i.id.eq_ignore_ascii_case("monarr_swarm")
                })
            {
                safe_indexers.push(serde_json::from_value(json!({"id":"monarr_swarm","name":"Mycelium","kind":"monarr_swarm","url":"monarr-swarm+https://swarm.local/","categories":[2000,5000],"hunt_enabled":true})).map_err(|e|MonarrError::Config(e.to_string()))?);
            }
            let hub = IndexerHub::from_configs_and_arr_with_proxy(
                &safe_indexers,
                &indexer_arr_sources,
                &cfg.indexers_proxy,
                cfg.web.enable_torznab_proxy,
                db.clone(),
                events.clone(),
            )?;
            if !local_secrets {
                if let Err(err) = hub.hydrate_from_db().await {
                    warn!(error = %err, "failed hydrating indexer telemetry from database");
                }
                hub.indexer_resource(
                    &vault,
                    monarr_core::IndexerResource::Tag,
                    monarr_core::IndexerResourceAction::List,
                )
                .await?;
            }
            hub
        };
        #[cfg(feature = "indexers")]
        registry
            .register_with_policy(
                Arc::new(indexers.clone()),
                !local_secrets && cfg.modules.is_enabled(ModuleId::Indexers),
                restart_policy,
            )
            .await;

        #[cfg(any(
            feature = "bt-external",
            feature = "usenet",
            feature = "crossseed",
            feature = "guardian",
            feature = "media-library"
        ))]
        let transfers = {
            let router = TransferRouter::new(cfg.clients.clone());
            let reg_pred = registry.clone();
            router.set_backend_enabled_predicate(Arc::new(move |kind| {
                reg_pred.is_enabled_sync(TransferRouter::module_id_for_backend_kind(kind))
            }));
            router
        };

        #[cfg(feature = "bt-external")]
        let bt_external_backends = if local_secrets {
            registry
                .register_with_policy(
                    Arc::new(ExternalClientsModule::with_events(
                        transfers.clone(),
                        events.clone(),
                    )),
                    false,
                    restart_policy,
                )
                .await;
            Arc::new(RwLock::new(Vec::new()))
        } else {
            let mut ext_backends: Vec<Arc<dyn monarr_core::TransferBackend>> = Vec::new();
            let mut qbit_backends: Vec<Arc<QbittorrentBackend>> = Vec::new();
            for mut qb_cfg in cfg.clients.all_qbittorrent_configs() {
                let pw_raw = qb_cfg.password.expose_secret().trim();
                if pw_raw == "[REDACTED]" || pw_raw.starts_with("${secret:") {
                    qb_cfg.password = SecretString::new(String::new());
                }
                if qb_cfg.api_key.as_ref().is_some_and(|s| {
                    let t = s.expose_secret().trim();
                    t.is_empty() || t == "[REDACTED]" || t.starts_with("${secret:")
                }) {
                    qb_cfg.api_key = None;
                }
                let req_vpn = qb_cfg.require_vpn_bound;
                let exp_iface = qb_cfg.require_vpn_interface.clone();
                let qb =
                    Arc::new(QbittorrentBackend::new(qb_cfg)?.with_vpn_policy(req_vpn, exp_iface));
                qbit_backends.push(Arc::clone(&qb));
                ext_backends.push(qb);
            }
            let transmissions = Self::transmission_backends(&cfg, &db, &events)?;
            for client in &transmissions {
                ext_backends.push(client.clone());
            }
            let enabled = cfg.modules.is_enabled(ModuleId::BtExternal);
            registry
                .register_with_policy(
                    Arc::new(ExternalClientsModule::with_events(
                        transfers.clone(),
                        events.clone(),
                    )),
                    enabled,
                    restart_policy,
                )
                .await;
            if enabled {
                for qb in &qbit_backends {
                    transfers.register_qbit_backend(Arc::clone(qb)).await;
                }
                transfers
                    .replace_transmission_instances(&transmissions)
                    .await;
            }
            Arc::new(RwLock::new(ext_backends))
        };

        let live_web_cfg = Arc::new(RwLock::new(cfg.web.clone()));
        #[cfg(feature = "usenet")]
        let usenet = {
            let usenet_cfg = if local_secrets {
                let mut detached = cfg.usenet.clone();
                detached.servers.clear();
                detached.queues.clear();
                detached.default_instance = None;
                detached
            } else {
                cfg.usenet.clone()
            };
            let usenet = Arc::new(usenet::UsenetModule::build(
                &usenet_cfg,
                &live_web_cfg,
                &db,
                &vault,
                &events,
                &transfers,
                &admission,
            )?);
            let enabled = !local_secrets && cfg.modules.is_enabled(ModuleId::Usenet);
            registry
                .register_with_policy(
                    Arc::clone(&usenet) as Arc<dyn monarr_core::Module>,
                    enabled,
                    restart_policy,
                )
                .await;
            if enabled {
                usenet.register(&transfers).await;
            }
            usenet
        };

        #[cfg(feature = "swarm")]
        let swarm = {
            let swarm_enabled = !local_secrets && cfg.modules.is_enabled(ModuleId::Swarm);
            let listen_addr = std::env::var("MONARR_SWARM_LISTEN_ADDR")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| monarr_swarm::DEFAULT_SWARM_LISTEN_ADDR.to_string());
            let swarm_cfg = monarr_swarm::SwarmConfig {
                enabled: swarm_enabled,
                data_dir: cfg.general.data_dir.join("swarm-data"),
                listen_addr,
                ..monarr_swarm::SwarmConfig::default()
            };
            let swarm_mod = Arc::new(monarr_swarm::SwarmModule::new(swarm_cfg, events.clone()));
            registry
                .register_with_policy(
                    Arc::clone(&swarm_mod) as Arc<dyn monarr_core::Module>,
                    swarm_enabled,
                    restart_policy,
                )
                .await;
            // Strictly lazy when `modules.swarm == false` or `local_secrets`:
            // `swarm-data/` is never created and `monarr.db` stays untouched.
            if swarm_enabled {
                let backend = swarm_mod.ensure_opened().await?;
                #[cfg(any(
                    feature = "bt-external",
                    feature = "usenet",
                    feature = "crossseed",
                    feature = "guardian",
                    feature = "media-library"
                ))]
                transfers.register_swarm_backend(backend).await?;
                #[cfg(not(any(
                    feature = "bt-external",
                    feature = "usenet",
                    feature = "crossseed",
                    feature = "guardian",
                    feature = "media-library"
                )))]
                let _ = backend;
            }
            swarm_mod
        };
        #[cfg(feature = "swarm")]
        let swarm_adapter = {
            let open_now = swarm.backend_if_open().await.is_some();
            let adapter = Arc::new(swarm_bridge::SwarmCatalogRuntimeAdapter::new(
                Arc::clone(&swarm),
                open_now,
            ));
            if open_now {
                adapter.refresh_status().await;
            }
            #[cfg(feature = "indexers")]
            indexers
                .set_swarm_catalog_provider(Some(
                    Arc::clone(&adapter) as Arc<dyn monarr_indexers::swarm::SwarmCatalogProvider>
                ))
                .await;
            #[cfg(not(any(feature = "indexers", feature = "web")))]
            let _ = &adapter;
            adapter
        };

        let hmac_secret = db.ensure_vault_sealed_artwork_hmac_secret(&vault).await?;
        let art_max_mb = cfg
            .media
            .artwork_cache_max_mb
            .max(cfg.plex.artwork_cache_max_mb);
        let artwork_store = Arc::new(monarr_storage::ArtworkStore::new(
            cfg.general.data_dir.join("cache").join("artwork"),
            art_max_mb,
            hmac_secret.expose_secret().as_bytes(),
        )?);

        #[cfg(feature = "media-library")]
        let media = {
            let media_arr_sources: Vec<monarr_core::config::ArrSourceConfig> = cfg
                .arr_sync
                .iter()
                .filter(|s| s.kind != ArrAppKind::Prowlarr)
                .cloned()
                .collect();
            let m = Arc::new(MediaManager::with_discovery(
                cfg.media.clone(),
                cfg.storage.import_mode,
                cfg.media.discovery_roots.clone(),
                media_arr_sources,
                db.clone(),
                storage.clone(),
                indexers.clone(),
                transfers.clone(),
                events.clone(),
            ));
            m.set_artwork_store(Arc::clone(&artwork_store));
            m.set_pending_release_vault(vault.clone());
            m.set_mutation_policy(cfg.general.mutation_policy());
            m.set_storage_media_roots(cfg.storage.media_roots.clone());
            m.set_storage_download_roots(configured_download_roots_for_config(&cfg));
            m.set_admission(admission.clone());
            m.enable_audio_validation(root_cancel.clone());
            m.set_reader_proof_validator(Arc::new(|source: &std::path::Path| {
                validate_reader_source_with_child(source)
            }));
            #[cfg(all(unix, feature = "archive"))]
            if cfg.media.torrent_archive_root.is_some() {
                m.set_torrent_archive_processor(Arc::new(
                    torrent_archive::RuntimeTorrentArchiveProcessor::new(
                        &cfg,
                        admission.clone(),
                        root_cancel.clone(),
                    )
                    .with_vault(db.clone(), vault.clone()),
                ));
            }
            #[cfg(not(all(unix, feature = "archive")))]
            if cfg.media.torrent_archive_root.is_some() {
                tracing::warn!(
                    reason = crate::runtime::missing_archive_capability_reason(),
                    "media.torrent_archive_root is configured, but native archive extraction capability is missing in this build"
                );
                m.set_torrent_archive_processor(Arc::new(MissingArchiveCapabilityProcessor));
            }
            m
        };

        #[cfg(feature = "media-tv")]
        registry
            .register_with_policy(
                Arc::new(monarr_media::TvMediaModule::new(Arc::clone(&media))),
                !local_secrets && cfg.modules.is_enabled(ModuleId::MediaTv),
                restart_policy,
            )
            .await;

        #[cfg(feature = "media-movies")]
        registry
            .register_with_policy(
                Arc::new(monarr_media::MovieMediaModule::new(Arc::clone(&media))),
                !local_secrets && cfg.modules.is_enabled(ModuleId::MediaMovies),
                restart_policy,
            )
            .await;

        let shared_cfg = Arc::new(RwLock::new(cfg.clone()));

        #[cfg(feature = "media-subtitles")]
        let (os_user_sec, os_pass_sec, subdl_key_sec) = (
            read_vault_secret_opt(&db, &vault, "media.opensubtitles_username").await,
            read_vault_secret_opt(&db, &vault, "media.opensubtitles_password").await,
            read_vault_secret_opt(&db, &vault, "media.subdl_api_key").await,
        );
        #[cfg(feature = "media-subtitles")]
        let bazarr = {
            let lock_cfg = Arc::clone(&shared_cfg);
            SubtitleModule::new(db.clone(), cfg.media.subtitle_languages.clone())
                .with_events(events.clone())
                .with_api_key(
                    cfg.media
                        .opensubtitles_api_key
                        .as_ref()
                        .map(|s| s.expose_secret().to_string()),
                )
                .with_subtitles_config(cfg.arr.subtitles.clone())
                .with_mutation_lock_check(Arc::new(move || {
                    lock_cfg
                        .try_read()
                        .map(|c| c.general.lock_runtime_mutations)
                        .unwrap_or(true)
                }))
        };
        #[cfg(feature = "media-subtitles")]
        registry
            .register_with_policy(
                Arc::new(bazarr.clone()),
                !local_secrets && cfg.modules.is_enabled(ModuleId::MediaSubtitles),
                restart_policy,
            )
            .await;

        #[cfg(any(
            feature = "guardian",
            feature = "retention",
            feature = "policy-sync",
            feature = "crossseed"
        ))]
        let scheduled_write_runtime: Arc<
            std::sync::OnceLock<std::sync::Weak<MonarrRuntime>>,
        > = Arc::new(std::sync::OnceLock::new());
        #[cfg(any(
            feature = "guardian",
            feature = "retention",
            feature = "policy-sync",
            feature = "crossseed"
        ))]
        let scheduled_write_gate = |owner| -> Arc<dyn monarr_core::ScheduledWriteGate> {
            Arc::new(RuntimeScheduledWriteGate {
                owner,
                runtime: Arc::clone(&scheduled_write_runtime),
                cancel: core_cancel.clone(),
            })
        };

        // Keep one local, nonblocking reader predicate across all cleanup paths.
        // A stream can outlive the module admitting it. An unavailable Plex
        // observer cannot prove that configured external playback is idle.
        #[cfg(any(feature = "guardian", feature = "retention"))]
        let playback_hold: Arc<dyn Fn() -> bool + Send + Sync> = {
            let runtime = Arc::clone(&scheduled_write_runtime);
            Arc::new(move || {
                let Some(rt) = runtime.get().and_then(std::sync::Weak::upgrade) else {
                    return true;
                };
                #[cfg(feature = "mediaserver")]
                if rt.mediaserver.retention_stream_hold() {
                    return true;
                }
                #[cfg(feature = "plex")]
                if rt.gate(ModuleId::Plex).is_ok() {
                    return rt.plex.retention_stream_hold();
                }
                let Ok(cfg) = rt.config.try_read() else {
                    return true;
                };
                cfg.effective_plex_config().enabled
            })
        };
        #[cfg(feature = "guardian")]
        let guardian = {
            let protected_cfg = Arc::clone(&shared_cfg);
            let g = GuardianEngine::new(
                cfg.guardian.clone(),
                cfg.storage.download_roots.clone(),
                db.clone(),
                transfers.clone(),
                events.clone(),
            )
            .with_playback_hold(Arc::clone(&playback_hold))
            .with_orphan_exclusions(Arc::new(move || {
                let cfg = protected_cfg.try_read().map_err(|_| {
                    MonarrError::Policy("orphan scan held while configuration changes".into())
                })?;
                let mut roots = collect_mediaserver_allowed_roots(&cfg);
                roots.push(cfg.storage.staging_dir.clone());
                roots.extend(cfg.media.torrent_archive_root.clone());
                roots.push(cfg.crossseed.link_dir.clone());
                roots.retain(|root| !root.as_os_str().is_empty());
                Ok(roots)
            }));
            g.set_mutation_policy(cfg.general.mutation_policy());
            g.set_scheduled_write_gate(Some(scheduled_write_gate(ModuleId::Guardian)));
            if !local_secrets {
                if let Err(err) = g.reload_rules_from_db().await {
                    warn!(error = %err, "failed loading guardian rules from database at startup");
                }
            }
            g
        };
        #[cfg(feature = "guardian")]
        let cleanuperr_runner = CleanuperrRunner::new(
            guardian.clone(),
            db.clone(),
            transfers.clone(),
            events.clone(),
            cfg.guardian.cleanuperr.clone(),
            cfg.general.mutation_policy(),
        )
        .with_scheduled_write_gate(Some(scheduled_write_gate(ModuleId::Guardian)));
        #[cfg(feature = "guardian")]
        guardian.attach_cleanuperr(cleanuperr_runner.clone());
        #[cfg(feature = "guardian")]
        registry
            .register_with_policy(
                Arc::new(guardian.clone()),
                !local_secrets && cfg.modules.is_enabled(ModuleId::Guardian),
                restart_policy,
            )
            .await;

        #[cfg(feature = "crossseed")]
        let crossseed = {
            let cs = CrossSeedEngine::new(
                cfg.crossseed.clone(),
                db.clone(),
                storage.clone(),
                transfers.clone(),
                events.clone(),
            )
            .with_admission(admission.clone());
            cs.set_scheduled_write_gate(Some(scheduled_write_gate(ModuleId::CrossSeed)));
            cs.set_http_pool(Some(Arc::new(http_pool.clone()))).await;
            #[cfg(feature = "indexers")]
            cs.set_indexer_source(Some(Arc::new(RuntimeCrossSeedIndexerSource {
                hub: indexers.clone(),
            })))
            .await;
            #[cfg(feature = "guardian")]
            {
                let g_eval = guardian.clone();
                cs.set_safety_evaluator(Some(Arc::new(
                    move |t: &TransferInfo, now: chrono::DateTime<chrono::Utc>| {
                        g_eval.evaluate_transfer_safety(t, now)
                    },
                )))
                .await;
            }
            cs
        };
        #[cfg(feature = "crossseed")]
        registry
            .register_with_policy(
                Arc::new(crossseed.clone()),
                !local_secrets && cfg.modules.is_enabled(ModuleId::CrossSeed),
                restart_policy,
            )
            .await;

        #[cfg(feature = "racer")]
        let (racer, racer_store, racer_supervisor) = {
            let mut racer_cfg = cfg.racer.clone();
            // Managed dynamically via RacerNetworkSupervisor + racer_networks SQLite table.
            racer_cfg.irc_networks.clear();
            let eng = RacerEngine::new(racer_cfg, events.clone());
            let store = Arc::new(RacerStore::with_vault(
                Arc::new(db.clone()),
                Arc::new(vault.clone()),
            ));
            eng.attach_store(Arc::clone(&store));
            if !local_secrets {
                if let Err(err) = store
                    .migrate_toml_networks_if_empty(&cfg.racer.irc_networks)
                    .await
                {
                    warn!(error = %err, "failed migrating TOML IRC networks to racer_networks table");
                }
                if let Err(err) = store
                    .migrate_toml_filters_if_empty(&cfg.racer.filters)
                    .await
                {
                    warn!(error = %err, "failed migrating TOML racer filters to racer_filters table");
                    eng.hold_unsaved_toml_filters(&err);
                }
                if let Err(err) = eng.reload_from_store().await {
                    warn!(error = %err, "failed loading racer filters/actions from RacerStore");
                }
            }
            let sup = Arc::new(monarr_racer::RacerNetworkSupervisor::new_inactive(
                Arc::new(eng.callback_handle()),
            ));
            eng.attach_supervisor(Arc::clone(&sup));
            (eng, store, sup)
        };
        #[cfg(feature = "racer")]
        registry
            .register_with_policy(
                Arc::new(racer.clone()),
                !local_secrets && cfg.modules.is_enabled(ModuleId::Racer),
                restart_policy,
            )
            .await;

        #[cfg(all(
            feature = "indexers",
            any(feature = "crossseed", feature = "media-library")
        ))]
        {
            #[cfg(feature = "racer")]
            let resolver: Arc<dyn monarr_core::AnnounceDownloadResolver> =
                Arc::new(CompositeAnnounceResolver {
                    hub: indexers.clone(),
                    racer_resolver: Arc::new(
                        monarr_racer::RacerAnnounceResolver::new(
                            Arc::clone(racer.secret_cache()),
                            http_pool.clone(),
                        )
                        .with_vault(Arc::new(db.clone()), Arc::new(vault.clone())),
                    ),
                });
            #[cfg(not(feature = "racer"))]
            let resolver: Arc<dyn monarr_core::AnnounceDownloadResolver> =
                Arc::new(indexers.clone());
            #[cfg(feature = "crossseed")]
            crossseed
                .set_announce_resolver(Some(resolver.clone()))
                .await;
            #[cfg(feature = "media-library")]
            media.set_announce_resolver(Some(resolver));
        }

        #[cfg(feature = "mediaserver")]
        let mediaserver = {
            if cfg.modules.is_enabled(ModuleId::MediaServer) {
                MediaServerEngine::validate_config(&cfg.mediaserver)?;
            }
            let mut eng = MediaServerEngine::new_with_admission(
                cfg.mediaserver.clone(),
                db.clone(),
                admission.clone(),
            )
            .with_allowed_media_roots(collect_mediaserver_allowed_roots(&cfg))
            .with_feed_access(build_mediaserver_feed_access_policy(&shared_cfg, &registry));
            #[cfg(all(
                unix,
                feature = "reader-check",
                feature = "media-illustrated",
                feature = "mediaserver"
            ))]
            {
                eng = eng.with_reader_pages(
                    Arc::new(build_mediaserver_reader_pages_access_policy(
                        &shared_cfg,
                        &registry,
                    )),
                    Arc::new(crate::reader_check::extract_verified_page),
                );
            }
            #[cfg(feature = "web")]
            {
                let (sess_hdr, sess_nonce) = monarr_web::internal_session_auth_header();
                let (lan_hdr, lan_nonce) = monarr_web::internal_lan_bypass_header();
                eng = eng
                    .with_trusted_internal_header(sess_hdr, sess_nonce)
                    .with_trusted_internal_header(lan_hdr, lan_nonce);
            }
            if let Some(ref tok) = cfg.web.auth_token {
                let raw = tok.expose_secret().trim();
                if !raw.is_empty() {
                    eng = eng.with_auth_token(raw);
                }
            }
            eng
        };
        #[cfg(feature = "mediaserver")]
        registry
            .register_with_policy(
                Arc::new(mediaserver.clone()),
                !local_secrets && cfg.modules.is_enabled(ModuleId::MediaServer),
                restart_policy,
            )
            .await;

        #[cfg(feature = "plex")]
        let plex = PlexEngine::new_with_artwork(
            &cfg,
            db.clone(),
            events.clone(),
            Arc::clone(&artwork_store),
        )
        .await?;
        #[cfg(feature = "plex")]
        registry
            .register_with_policy(
                Arc::new(plex.clone()),
                !local_secrets && cfg.modules.is_enabled(ModuleId::Plex),
                restart_policy,
            )
            .await;
        #[cfg(all(feature = "plex", feature = "media-library"))]
        if !local_secrets && cfg.modules.is_enabled(ModuleId::Plex) {
            media.set_plex_handled_externally(true);
        }

        #[cfg(feature = "media-feeds")]
        let youtube = monarr_arr::domains::youtube::YouTubeEngine::with_admission(
            cfg.arr.feeds.clone(),
            db.clone(),
            events.clone(),
            vault.clone(),
            admission.clone(),
            memory_budget.clone(),
        );
        #[cfg(feature = "media-feeds")]
        let rss_feeds = monarr_arr::domains::feeds::RssFeedEngine::from_youtube(&youtube);
        #[cfg(feature = "media-feeds")]
        registry
            .register_with_policy(
                Arc::new(monarr_arr::domains::feeds::FeedsMediaModule::with_rss(
                    youtube.clone(),
                    rss_feeds.clone(),
                )),
                !local_secrets && cfg.modules.is_enabled(ModuleId::MediaFeeds),
                restart_policy,
            )
            .await;

        #[cfg(feature = "media-music")]
        registry
            .register_with_policy(
                Arc::new(monarr_media::CatalogMediaModule::new(
                    media.clone(),
                    Arc::new(monarr_arr::domains::music::MusicCatalogModule::new(
                        db.clone(),
                    )),
                )),
                !local_secrets && cfg.modules.is_enabled(ModuleId::MediaMusic),
                restart_policy,
            )
            .await;

        #[cfg(feature = "media-books")]
        registry
            .register_with_policy(
                Arc::new(monarr_media::CatalogMediaModule::new(
                    media.clone(),
                    Arc::new(monarr_arr::domains::reading::ReadingCatalogModule::books(
                        db.clone(),
                    )),
                )),
                !local_secrets && cfg.modules.is_enabled(ModuleId::MediaBooks),
                restart_policy,
            )
            .await;

        #[cfg(feature = "media-illustrated")]
        registry
            .register_with_policy(
                Arc::new(monarr_media::CatalogMediaModule::new(
                    media.clone(),
                    Arc::new(
                        monarr_arr::domains::reading::ReadingCatalogModule::illustrated(db.clone()),
                    ),
                )),
                !local_secrets && cfg.modules.is_enabled(ModuleId::MediaIllustrated),
                restart_policy,
            )
            .await;

        #[cfg(feature = "transcode")]
        let tdarr = TranscodeEngine::new(cfg.arr.transcode.clone(), db.clone(), events.clone());
        #[cfg(feature = "transcode")]
        registry
            .register_with_policy(
                Arc::new(tdarr.clone()),
                !local_secrets && cfg.modules.is_enabled(ModuleId::Transcode),
                restart_policy,
            )
            .await;

        #[cfg(feature = "integrity")]
        let checkrr = IntegrityEngine::new(cfg.arr.integrity.clone(), db.clone(), events.clone());
        #[cfg(feature = "integrity")]
        registry
            .register_with_policy(
                Arc::new(checkrr.clone()),
                !local_secrets && cfg.modules.is_enabled(ModuleId::Integrity),
                restart_policy,
            )
            .await;

        #[cfg(feature = "collections")]
        let kometa = {
            let originals_dir = cfg.general.data_dir.join("artwork").join("originals");
            #[allow(unused_mut)]
            let mut k = CollectionsEngine::new_with_admission(
                cfg.arr.collections.clone(),
                db.clone(),
                admission.clone(),
            )
            .with_http_pool(http_pool.clone())
            .with_events(events.clone());
            #[cfg(any(feature = "media-tv", feature = "media-movies"))]
            {
                k = k
                    .with_metadata_provider(Arc::new(RuntimeCollectionMetadataProvider {
                        media: Arc::clone(&media),
                        config: Arc::clone(&shared_cfg),
                        db: db.clone(),
                        vault: vault.clone(),
                        http_pool: http_pool.clone(),
                    }))
                    .with_missing_adder(Arc::new(RuntimeMissingMediaAdder {
                        media: Arc::clone(&media),
                        config: Arc::clone(&shared_cfg),
                    }));
            }
            match k.with_originals_dir(originals_dir) {
                Ok(with_dir) => with_dir,
                Err(err) => {
                    warn!(error = %err, "failed configuring kometa originals dir; using fallback");
                    #[allow(unused_mut)]
                    let mut fallback = CollectionsEngine::new_with_admission(
                        cfg.arr.collections.clone(),
                        db.clone(),
                        admission.clone(),
                    )
                    .with_http_pool(http_pool.clone())
                    .with_events(events.clone());
                    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
                    {
                        fallback = fallback
                            .with_metadata_provider(Arc::new(RuntimeCollectionMetadataProvider {
                                media: Arc::clone(&media),
                                config: Arc::clone(&shared_cfg),
                                db: db.clone(),
                                vault: vault.clone(),
                                http_pool: http_pool.clone(),
                            }))
                            .with_missing_adder(Arc::new(RuntimeMissingMediaAdder {
                                media: Arc::clone(&media),
                                config: Arc::clone(&shared_cfg),
                            }));
                    }
                    fallback
                }
            }
        };
        #[cfg(feature = "collections")]
        registry
            .register_with_policy(
                Arc::new(kometa.clone()),
                !local_secrets && cfg.modules.is_enabled(ModuleId::Collections),
                restart_policy,
            )
            .await;

        #[cfg(feature = "policy-sync")]
        let recyclarr =
            PolicySyncEngine::new(cfg.arr.policy_sync.clone(), db.clone(), events.clone())
                .with_http_pool(http_pool.clone())
                .with_admission(admission.clone())
                .with_write_gate(scheduled_write_gate(ModuleId::PolicySync));
        #[cfg(feature = "policy-sync")]
        registry
            .register_with_policy(
                Arc::new(recyclarr.clone()),
                !local_secrets && cfg.modules.is_enabled(ModuleId::PolicySync),
                restart_policy,
            )
            .await;

        #[cfg(feature = "requests")]
        let auth_service =
            AuthService::new(db.clone(), vault.clone()).with_admission(admission.clone());

        #[cfg(feature = "requests")]
        let seerr = {
            let eng = RequestsEngine::new(cfg.arr.requests.clone(), db.clone(), events.clone());
            #[cfg(any(feature = "media-tv", feature = "media-movies"))]
            let eng = eng.with_provisioner(Arc::new(MediaRequestProvisioner {
                media: Arc::clone(&media),
                config: Arc::clone(&shared_cfg),
            }));
            eng
        };
        #[cfg(feature = "requests")]
        registry
            .register_with_policy(
                Arc::new(seerr.clone()),
                !local_secrets && cfg.modules.is_enabled(ModuleId::Requests),
                restart_policy,
            )
            .await;

        #[cfg(all(feature = "requests", feature = "media-library"))]
        let watchlist_submitter: Arc<dyn monarr_media::WatchlistSubmitter> = {
            let submitter: Arc<dyn monarr_media::WatchlistSubmitter> =
                Arc::new(RuntimeWatchlistSubmitter {
                    seerr: seerr.clone(),
                    auth_service: auth_service.clone(),
                    registry: registry.clone(),
                    config: Arc::clone(&shared_cfg),
                });
            media.set_watchlist_submitter(Arc::downgrade(&submitter));
            submitter
        };

        #[allow(unused_variables)]
        let stream_defer_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));

        #[cfg(feature = "retention")]
        let maintainerr = {
            let eng = RetentionEngine::new(cfg.arr.retention.clone(), db.clone(), events.clone());
            #[cfg(feature = "guardian")]
            let eng = eng.with_safety_checker(Arc::new(RuntimeRetentionSafetyChecker {
                guardian: guardian.clone(),
                db: db.clone(),
                transfers: transfers.clone(),
            }));
            let lock_cfg = Arc::clone(&shared_cfg);
            let preview_cfg = Arc::clone(&shared_cfg);
            eng.with_stream_deferral_check(playback_hold)
                .with_mutation_lock_check(Arc::new(move || {
                    lock_cfg
                        .try_read()
                        .map(|c| c.general.lock_runtime_mutations)
                        .unwrap_or(true)
                }))
                .with_staging_preview_check(Arc::new(move || {
                    preview_cfg
                        .try_read()
                        .map(|c| c.effective_plex_config().enabled)
                        .unwrap_or(true)
                }))
                .with_scheduled_write_gate(Some(scheduled_write_gate(ModuleId::Retention)))
        };
        #[cfg(feature = "retention")]
        registry
            .register_with_policy(
                Arc::new(maintainerr.clone()),
                !local_secrets && cfg.modules.is_enabled(ModuleId::Retention),
                restart_policy,
            )
            .await;

        #[cfg(feature = "notifications")]
        let notifiarr =
            NotificationsEngine::new(cfg.arr.notifications.clone(), db.clone(), events.clone())
                .with_vault(vault.clone())
                .with_email_adapter(Arc::new(RuntimeEmailDeliveryAdapter {
                    config: Arc::clone(&shared_cfg),
                }));
        #[cfg(feature = "notifications")]
        registry
            .register_with_policy(
                Arc::new(notifiarr.clone()),
                !local_secrets && cfg.modules.is_enabled(ModuleId::Notifications),
                restart_policy,
            )
            .await;

        #[cfg(feature = "live-tv")]
        let livetv = {
            let memory_monitor = Arc::new(monarr_kernel::MemoryPressureMonitor::new(
                memory_budget.clone(),
            ));
            let engine = LiveTvEngine::new(
                cfg.arr.live_tv.clone(),
                cfg.general.data_dir.clone(),
                db.clone(),
                vault.clone(),
                http_pool.clone(),
                admission.clone(),
                memory_monitor,
                events.clone(),
            )
            .with_media_roots(
                cfg.media.movie_root.clone(),
                cfg.media.tv_root.clone(),
                cfg.storage.staging_dir.clone(),
            );
            let engine = match cfg.web.auth_token.as_ref() {
                Some(tok) if !tok.expose_secret().trim().is_empty() => {
                    engine.with_jellyfin_auth_token(tok.expose_secret())
                }
                _ => engine,
            };
            if !local_secrets {
                match engine.migrate_legacy_kv_channels().await {
                    Ok(migrated) if migrated > 0 => {
                        tracing::info!(
                            migrated,
                            "migrated legacy kv_settings Live TV channels into normalized 0031 tables"
                        );
                    }
                    Ok(_) => {}
                    Err(err) => {
                        warn!(error = %err, "failed migrating legacy Live TV channels at boot");
                    }
                }
            }
            engine
        };
        #[cfg(feature = "live-tv")]
        registry
            .register_with_policy(
                Arc::new(livetv.clone()),
                !local_secrets && cfg.modules.is_enabled(ModuleId::LiveTv),
                restart_policy,
            )
            .await;

        #[cfg(feature = "horizon")]
        let horizon = Arc::new(HorizonEngine::new(Arc::clone(&shared_cfg), db.clone())?);
        #[cfg(feature = "horizon")]
        registry
            .register_with_policy(
                Arc::clone(&horizon) as Arc<dyn monarr_core::Module>,
                !local_secrets && cfg.modules.is_enabled(ModuleId::Horizon),
                restart_policy,
            )
            .await;

        #[cfg(feature = "racer")]
        let racer_policy_runtime: Arc<std::sync::OnceLock<std::sync::Weak<MonarrRuntime>>> =
            Arc::new(std::sync::OnceLock::new());

        #[cfg(feature = "racer")]
        {
            let secret_provider: Arc<dyn monarr_racer::TrackerSecretProvider> =
                Arc::new(monarr_racer::VaultSecretProvider::new(
                    Arc::new(db.clone()),
                    Arc::new(vault.clone()),
                ));
            let mut racer_resolver = monarr_racer::RacerAnnounceResolver::new(
                Arc::clone(racer.secret_cache()),
                http_pool.clone(),
            )
            .with_vault(Arc::new(db.clone()), Arc::new(vault.clone()));
            let _ = &mut racer_resolver;
            #[cfg(feature = "indexers")]
            let resolver: Arc<dyn monarr_core::AnnounceDownloadResolver> =
                Arc::new(CompositeAnnounceResolver {
                    hub: indexers.clone(),
                    racer_resolver: Arc::new(racer_resolver),
                });
            #[cfg(not(feature = "indexers"))]
            let resolver: Arc<dyn monarr_core::AnnounceDownloadResolver> = Arc::new(racer_resolver);
            #[cfg(any(
                feature = "bt-external",
                feature = "usenet",
                feature = "crossseed",
                feature = "guardian"
            ))]
            let tb_opt: Option<Arc<dyn monarr_core::TransferBackend>> =
                Some(Arc::new(transfers.clone()));
            #[cfg(not(any(
                feature = "bt-external",
                feature = "usenet",
                feature = "crossseed",
                feature = "guardian"
            )))]
            let tb_opt: Option<Arc<dyn monarr_core::TransferBackend>> = None;

            #[cfg(any(
                feature = "bt-external",
                feature = "usenet",
                feature = "crossseed",
                feature = "guardian"
            ))]
            let free_space_opt: Option<Arc<dyn monarr_racer::RacerFreeSpaceProvider>> =
                Some(Arc::new(RuntimeRacerFreeSpaceProvider {
                    transfers: transfers.clone(),
                }));
            #[cfg(not(any(
                feature = "bt-external",
                feature = "usenet",
                feature = "crossseed",
                feature = "guardian"
            )))]
            let free_space_opt: Option<Arc<dyn monarr_racer::RacerFreeSpaceProvider>> = None;

            #[cfg(feature = "notifications")]
            let notif_sink: Option<Arc<dyn monarr_racer::RacerNotificationSink>> =
                Some(Arc::new(RuntimeRacerNotificationSink {
                    notifiarr: notifiarr.clone(),
                    registry: registry.clone(),
                }));
            #[cfg(not(feature = "notifications"))]
            let notif_sink: Option<Arc<dyn monarr_racer::RacerNotificationSink>> = None;

            #[cfg(feature = "crossseed")]
            let cs_sink: Option<Arc<dyn monarr_racer::RacerCrossSeedSink>> =
                Some(Arc::new(RuntimeRacerCrossSeedSink {
                    crossseed: crossseed.clone(),
                    registry: registry.clone(),
                }));
            #[cfg(not(feature = "crossseed"))]
            let cs_sink: Option<Arc<dyn monarr_racer::RacerCrossSeedSink>> = None;

            let reservation_gate: Arc<dyn monarr_racer::RacerReservationGate> = Arc::new(
                monarr_racer::StoreReservationGate::new(Arc::clone(&racer_store)),
            );
            let runtime_policy: Arc<dyn monarr_racer::RacerRuntimePolicy> =
                Arc::new(RuntimeRacerAcquisitionPolicy {
                    runtime: Arc::clone(&racer_policy_runtime),
                    cancel: core_cancel.clone(),
                });

            racer.set_action_deps(monarr_racer::ActionExecutionDeps {
                resolver: Some(resolver),
                transfer_backend: tb_opt,
                free_space_provider: free_space_opt,
                notification_sink: notif_sink,
                cross_seed_sink: cs_sink,
                secret_provider: Some(secret_provider),
                store: Some(Arc::clone(&racer_store)),
                reservation_gate: Some(reservation_gate),
                runtime_policy: Some(runtime_policy),
                cancel: Some(core_cancel.child_token()),
                http: http_pool.clone(),
                events: events.clone(),
            });
        }

        #[cfg(all(any(target_os = "linux", all(test, unix)), feature = "media-subtitles"))]
        let recovery_providers;
        #[cfg(any(
            feature = "mediaserver",
            feature = "media-subtitles",
            feature = "media-feeds",
            feature = "collections",
            feature = "transcode",
            feature = "integrity"
        ))]
        let postprocess_worker = {
            let flag = Arc::clone(&stream_defer_flag);
            let worker = Arc::new(
                PostProcessWorker::new(
                    db.clone(),
                    cfg.arr.postprocess.clone(),
                    admission.clone(),
                    memory_budget.clone(),
                )
                .with_events(events.clone())
                .with_registry(registry.clone())
                .with_plex_deferral(Arc::new(move || {
                    flag.load(std::sync::atomic::Ordering::SeqCst)
                })),
            );
            #[cfg(feature = "media-subtitles")]
            {
                let providers: Vec<Arc<dyn monarr_postprocess::SubtitleProvider>> = vec![
                    Arc::new(
                        monarr_postprocess::OpenSubtitlesV1Provider::new(
                            db.clone(),
                            http_pool.clone(),
                        )
                        .with_credentials(None, os_user_sec, os_pass_sec)
                        .with_shared_api_key(bazarr.shared_opensubtitles_api_key()),
                    ),
                    Arc::new(
                        monarr_postprocess::SubdlProvider::new(http_pool.clone())
                            .with_api_key(subdl_key_sec),
                    ),
                    Arc::new(monarr_postprocess::PodnapisiProvider::new(
                        http_pool.clone(),
                    )),
                    Arc::new(monarr_postprocess::providers::GestdownProvider::new(
                        http_pool.clone(),
                    )),
                ];
                #[cfg(any(target_os = "linux", all(test, unix)))]
                {
                    recovery_providers = providers.clone();
                }
                let sync_eng = monarr_postprocess::SubtitleSyncEngine::new(
                    admission.clone(),
                    memory_budget.clone(),
                    &cfg.arr.subtitles,
                );
                let subtitle_cfg = Arc::clone(&shared_cfg);
                let sub_handler = monarr_postprocess::SubtitlePostProcessHandler::new(
                    db.clone(),
                    providers,
                    sync_eng,
                    admission.clone(),
                )
                .with_auto_live_check(Arc::new(move || {
                    subtitle_cfg
                        .try_read()
                        .map(|cfg| {
                            cfg.arr.subtitles.live_enabled && !cfg.general.lock_runtime_mutations
                        })
                        .unwrap_or(false)
                }));
                worker.register_handler(Arc::new(sub_handler));
                bazarr.set_wakeup_notify(worker.wakeup_handle());
            }
            #[cfg(feature = "collections")]
            kometa.set_wakeup_notify(worker.wakeup_handle());
            #[cfg(all(feature = "collections", feature = "plex"))]
            {
                let kh = KometaPostProcessHandler {
                    kometa: kometa.clone(),
                    plex: plex.clone(),
                };
                worker.register_handler(Arc::new(kh));
            }
            #[cfg(feature = "media-feeds")]
            {
                let fh = FeedsPostProcessHandler {
                    db: db.clone(),
                    cfg: Arc::clone(&shared_cfg),
                    admission: admission.clone(),
                    http_pool: http_pool.clone(),
                    rss_feeds: rss_feeds.clone(),
                };
                worker.register_handler(Arc::new(fh));
            }
            #[cfg(feature = "transcode")]
            {
                let th = TranscodePostProcessHandler {
                    tdarr: tdarr.clone(),
                    cfg: Arc::clone(&shared_cfg),
                    admission: admission.clone(),
                };
                worker.register_handler(Arc::new(th));
            }
            #[cfg(feature = "integrity")]
            {
                let ih = IntegrityPostProcessHandler {
                    checkrr: checkrr.clone(),
                    cfg: Arc::clone(&shared_cfg),
                };
                worker.register_handler(Arc::new(ih));
            }
            worker
        };

        let irc_bridge_telemetry = Arc::new(std::sync::Mutex::new(IrcBridgeTelemetry::default()));
        let http_client = http_pool.public_no_redirect().clone();
        let http_client_no_proxy = http_pool.no_proxy().clone();
        let artwork_enrichment_cache = Arc::new(ArtworkEnrichmentCache::new());
        let globe_inputs_cache = Arc::new(GlobeInputsCache::new());
        #[cfg(feature = "media-subtitles")]
        let wanted_subtitles_cache = Arc::new(WantedSubtitlesCache::new());
        #[cfg(feature = "swarm")]
        let (backfill, backfill_rx) = swarm_bridge::backfill::Backfill::new();
        let runtime = Arc::new(Self {
            base_config,
            config: shared_cfg,
            live_web_cfg,
            db,
            telemetry_db,
            vault,
            vault_checks: Default::default(),
            vault_persistent: true,
            web_token_startup_override,
            vault_key_source,
            storage,
            artwork_store,
            events: events.clone(),
            registry: registry.clone(),
            globe,
            irc_bridge_telemetry,
            http_client,
            http_client_no_proxy,
            memory_budget,
            admission,
            http_pool,
            root_cancel,
            core_cancel,
            #[cfg(feature = "web")]
            incidents: Default::default(),
            core_tasks: tokio::sync::Mutex::new(Vec::new()),
            transition_mutation_gate: Arc::new(RwLock::new(())),
            module_change: tokio::sync::Mutex::new(()),
            config_patch_lock: tokio::sync::Mutex::new(()),
            settings_recovery_required: std::sync::atomic::AtomicBool::new(false),
            artwork_enrichment_cache,
            poster_sheet_build: tokio::sync::Mutex::new(()),
            #[cfg(all(feature = "media-library", feature = "guardian"))]
            library_cleanup: Default::default(),
            globe_inputs_cache,
            #[cfg(feature = "media-subtitles")]
            wanted_subtitles_cache,
            #[cfg(any(feature = "indexers", feature = "media-library"))]
            indexers,
            #[cfg(feature = "indexers")]
            btn_rpc: Arc::new(RwLock::new(None)),
            #[cfg(any(
                feature = "bt-external",
                feature = "usenet",
                feature = "crossseed",
                feature = "guardian",
                feature = "media-library"
            ))]
            transfers,
            #[cfg(feature = "bt-external")]
            bt_external_backends,
            #[cfg(feature = "bt-external")]
            qbit_sigterm_tracker: monarr_clients::qbit_supervisor::SingleSigtermTracker::new(),
            #[cfg(feature = "bt-external")]
            qbit_hook_telemetry: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            #[cfg(feature = "bt-external")]
            qbit_tuners: Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
            #[cfg(feature = "usenet")]
            usenet,
            #[cfg(feature = "swarm")]
            swarm,
            #[cfg(feature = "swarm")]
            backfill,
            #[cfg(feature = "media-library")]
            media,
            #[cfg(feature = "crossseed")]
            crossseed,
            #[cfg(feature = "guardian")]
            guardian,
            #[cfg(feature = "guardian")]
            cleanuperr_runner,
            #[cfg(feature = "mediaserver")]
            mediaserver,
            #[cfg(any(
                feature = "mediaserver",
                feature = "media-subtitles",
                feature = "media-feeds",
                feature = "collections",
                feature = "transcode",
                feature = "integrity"
            ))]
            postprocess_worker,
            #[cfg(feature = "plex")]
            stream_defer_flag: Arc::clone(&stream_defer_flag),
            #[cfg(feature = "plex")]
            plex,
            #[cfg(feature = "media-subtitles")]
            bazarr,
            #[cfg(feature = "transcode")]
            tdarr,
            #[cfg(feature = "integrity")]
            checkrr,
            #[cfg(feature = "collections")]
            kometa,
            #[cfg(feature = "policy-sync")]
            recyclarr,
            #[cfg(feature = "requests")]
            seerr,
            #[cfg(feature = "requests")]
            auth_service,
            // Keep the trait object alive for the Weak reference stored on `media` without creating a cycle.
            #[cfg(all(feature = "requests", feature = "media-library"))]
            _watchlist_submitter: watchlist_submitter,
            #[cfg(feature = "retention")]
            maintainerr,
            #[cfg(feature = "notifications")]
            notifiarr,
            #[cfg(feature = "live-tv")]
            livetv,
            #[cfg(feature = "horizon")]
            horizon,
            #[cfg(feature = "racer")]
            racer,
            #[cfg(feature = "racer")]
            racer_store,
            #[cfg(feature = "racer")]
            racer_supervisor,
            #[cfg(feature = "media-feeds")]
            youtube,
            #[cfg(all(feature = "media-feeds", feature = "media-tv"))]
            youtube_completed_request: Default::default(),
            #[cfg(feature = "media-feeds")]
            rss_feeds,
        });
        #[cfg(feature = "racer")]
        let _ = racer_policy_runtime.set(Arc::downgrade(&runtime));
        #[cfg(any(
            feature = "guardian",
            feature = "retention",
            feature = "policy-sync",
            feature = "crossseed"
        ))]
        let _ = scheduled_write_runtime.set(Arc::downgrade(&runtime));

        #[cfg(any(
            feature = "mediaserver",
            feature = "media-subtitles",
            feature = "media-feeds",
            feature = "collections",
            feature = "transcode",
            feature = "integrity"
        ))]
        if background {
            let worker = Arc::clone(&runtime.postprocess_worker);
            let worker_cancel = runtime.core_cancel.child_token();
            let h = tokio::spawn(async move {
                if let Err(err) = worker.run(worker_cancel).await {
                    warn!(error = %err, "postprocess worker exited with error");
                }
            });
            core_tasks.push(("postprocess_worker", h));
        }

        #[cfg(all(any(target_os = "linux", all(test, unix)), feature = "media-subtitles"))]
        if serving && std::env::var("MONARR_LEGACY_SUBTITLE_RECOVERY").as_deref() == Ok("1") {
            let h = tokio::spawn(subtitle_recovery::run(runtime.clone(), recovery_providers));
            core_tasks.push(("subtitle_recovery", h));
        }

        #[cfg(feature = "mcp")]
        let mcp_server = McpServer::with_config_and_db(
            Arc::clone(&runtime) as Arc<dyn ControlPlane>,
            cfg.mcp.clone(),
            runtime.db.clone(),
        )
        .with_remote_approval_gate(Arc::new(HttpMcpOperatorApprovalGate));
        #[cfg(feature = "mcp")]
        registry
            .register_with_policy(
                Arc::new(mcp_server.clone()),
                !local_secrets && cfg.modules.is_enabled(ModuleId::Mcp),
                restart_policy,
            )
            .await;

        #[cfg(all(feature = "live-tv", feature = "plex"))]
        if background {
            let mut epg_rx = runtime.events.subscribe();
            let epg_cancel = runtime.core_cancel.child_token();
            let epg_cfg = Arc::clone(&runtime.config);
            let epg_plex = runtime.plex.clone();
            let epg_handle = tokio::spawn(async move {
                loop {
                    tokio::select! {
                        _ = epg_cancel.cancelled() => break,
                        ev = epg_rx.recv() => {
                            match ev {
                                Ok(monarr_core::MonarrEvent::LiveTvEpgSynced {
                                    epg_source_id,
                                    ..
                                }) => {
                                    let should_reload = {
                                        let guard = epg_cfg.read().await;
                                        guard.modules.is_enabled(ModuleId::Plex)
                                            && guard.arr.live_tv.plex_dvr_reload_on_epg_sync
                                    };
                                    if should_reload {
                                        match epg_plex.reload_dvr_guide().await {
                                            Ok(reloaded) => tracing::info!(
                                                epg_source_id = %epg_source_id,
                                                dvrs_reloaded = reloaded,
                                                "reloaded Plex DVR guide after Live TV EPG sync"
                                            ),
                                            Err(err) => warn!(
                                                epg_source_id = %epg_source_id,
                                                error = %err,
                                                "failed reloading Plex DVR guide after Live TV EPG sync"
                                            ),
                                        }
                                    }
                                }
                                Ok(monarr_core::MonarrEvent::LiveTvDvrCompleted {
                                    recording_id,
                                    target_kind,
                                    output_path,
                                    ..
                                }) => {
                                    let should_scan = {
                                        let guard = epg_cfg.read().await;
                                        guard.modules.is_enabled(ModuleId::Plex)
                                            && guard.arr.live_tv.vod_auto_plex_scan
                                    };
                                    if should_scan {
                                        let kind = if target_kind.eq_ignore_ascii_case("movie") {
                                            monarr_core::MediaKind::Movie
                                        } else {
                                            monarr_core::MediaKind::Tv
                                        };
                                        epg_plex
                                            .enqueue_import_scan(
                                                kind,
                                                std::path::Path::new(&output_path),
                                            )
                                            .await;
                                        tracing::info!(
                                            recording_id = %recording_id,
                                            path = %output_path,
                                            "enqueued Plex library scan after DVR recording"
                                        );
                                    }
                                }
                                Ok(monarr_core::MonarrEvent::LiveTvVodDownloaded {
                                    download_id,
                                    vod_kind,
                                    output_path,
                                    ..
                                }) => {
                                    let should_scan = {
                                        let guard = epg_cfg.read().await;
                                        guard.modules.is_enabled(ModuleId::Plex)
                                            && guard.arr.live_tv.vod_auto_plex_scan
                                    };
                                    if should_scan {
                                        let kind = if vod_kind.eq_ignore_ascii_case("movie") {
                                            monarr_core::MediaKind::Movie
                                        } else {
                                            monarr_core::MediaKind::Tv
                                        };
                                        epg_plex
                                            .enqueue_import_scan(
                                                kind,
                                                std::path::Path::new(&output_path),
                                            )
                                            .await;
                                        tracing::info!(
                                            download_id = %download_id,
                                            path = %output_path,
                                            "enqueued Plex library scan after IPTV VOD download"
                                        );
                                    }
                                }
                                Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                            }
                        }
                    }
                }
            });
            core_tasks.push(("livetv_epg_plex_reload", epg_handle));
        }

        #[cfg(feature = "web")]
        {
            #[cfg(all(feature = "mediaserver", feature = "live-tv"))]
            let media_router = Some(
                runtime
                    .mediaserver
                    .clone()
                    .router()
                    .merge(runtime.livetv.jellyfin_livetv_router()),
            );
            #[cfg(all(feature = "mediaserver", not(feature = "live-tv")))]
            let media_router = Some(runtime.mediaserver.clone().router());
            #[cfg(all(not(feature = "mediaserver"), feature = "live-tv"))]
            let media_router = Some(runtime.livetv.jellyfin_livetv_router());
            #[cfg(all(not(feature = "mediaserver"), not(feature = "live-tv")))]
            let media_router = None;

            #[cfg(feature = "live-tv")]
            let livetv_router = {
                let (hdr_name, hdr_nonce) = monarr_web::internal_session_auth_header();
                Some(
                    runtime
                        .livetv
                        .protocol_router()
                        .merge(runtime.livetv.admin_stream_router(hdr_name, hdr_nonce)),
                )
            };
            #[cfg(not(feature = "live-tv"))]
            let livetv_router = None;

            #[cfg(feature = "mcp")]
            let mcp_opt: Option<Arc<dyn monarr_kernel::McpHttpBridge>> = Some(Arc::new(mcp_server));
            #[cfg(not(feature = "mcp"))]
            let mcp_opt: Option<Arc<dyn monarr_kernel::McpHttpBridge>> = None;

            let web_mod = WebServerModule::with_live_config(
                WebAppState {
                    cfg: cfg.web.clone(),
                    control: Arc::clone(&runtime) as Arc<dyn ControlPlane>,
                    mcp: mcp_opt,
                    events,
                },
                media_router,
                Arc::clone(&runtime.live_web_cfg),
            )
            .with_livetv_router(livetv_router)
            .with_listener(web_listener);
            #[cfg(feature = "swarm")]
            let web_mod = web_mod.with_swarm_torznab_provider(Some(Arc::clone(&swarm_adapter)
                as Arc<dyn monarr_web::prowlarr_routes::parity_ext::SwarmTorznabProvider>));
            registry
                .register_with_policy(
                    Arc::new(web_mod),
                    !local_secrets && cfg.modules.is_enabled(ModuleId::Web),
                    restart_policy,
                )
                .await;
        }

        if cli_or_serve {
            if let Err(err) = runtime.revalidate_writer_fence_on_startup().await {
                warn!(
                    error = %err,
                    "startup writer fence revalidation held protected writers stopped"
                );
            }
            if background {
                runtime.spawn_core_background_tasks(
                    &cfg,
                    serving,
                    local_secrets,
                    (triage_events, email_events, defer_events),
                    stream_defer_flag,
                    &mut core_tasks,
                );
            }

            match runtime.load_native_indexers_from_db().await {
                Ok(count) if count > 0 => {
                    tracing::info!(count, "vault/db: loaded native indexers from database");
                }
                Ok(_) => {}
                Err(err) => {
                    warn!(error = %err, "failed loading native indexers from database at startup");
                }
            }

            match runtime.wire_btn_secret_inner(serving).await {
                Ok(true) => {
                    tracing::info!(
                        "vault: wired btn.api_key -> btn-rpc indexer & guardian BTN live sync"
                    );
                }
                Ok(false) => {}
                Err(err) => {
                    warn!(error = %err, "failed wiring btn.api_key from vault at startup");
                }
            }

            match runtime.wire_ptp_secret().await {
                Ok(true) => {
                    tracing::info!("vault: wired ptp.api_user + ptp.api_key -> ptp-native indexer");
                }
                Ok(false) => {}
                Err(err) => {
                    warn!(error = %err, "failed wiring ptp secrets from vault at startup");
                }
            }

            if background {
                // Background Swarm Globe snapshot warmer & privacy-preserving flow history collector (zero IPs stored).
                // Note: initial WAN home detection is already spawned as tracked task `globe_wan_detect`.
                runtime.spawn_globe_collector_task(local_secrets, &mut core_tasks);
                #[cfg(feature = "swarm")]
                if !local_secrets {
                    if runtime.swarm.config().enabled {
                        let owner = Arc::downgrade(&runtime);
                        let stop = runtime.core_cancel.child_token();
                        let module = runtime.swarm.clone();
                        let library = runtime.db.clone();
                        let secrets = runtime.vault.clone();
                        core_tasks.push((
                            "swarm_membership",
                            tokio::spawn(async move {
                                module
                                    .run_membership_worker(&library, &secrets, stop, move || {
                                        let owner = owner.clone();
                                        async move {
                                            let rt = owner.upgrade()?;
                                            rt.gate(ModuleId::Swarm).ok()?;
                                            let guard = rt
                                                .transition_mutation_gate
                                                .clone()
                                                .try_read_owned()
                                                .ok()?;
                                            rt.ensure_mutations_allowed("mycelium").await.ok()?;
                                            Some(guard)
                                        }
                                    })
                                    .await;
                            }),
                        ));
                    }
                    let worker = runtime.backfill.clone();
                    let owner = Arc::downgrade(&runtime);
                    let module = runtime.swarm.clone();
                    let library = runtime.db.clone();
                    let secrets = runtime.vault.clone();
                    let cancel = runtime.core_cancel.child_token();
                    core_tasks.push((
                        "swarm_backfill",
                        tokio::spawn(async move {
                            worker
                                .worker(backfill_rx, module, library, secrets, cancel, move || {
                                    let owner = owner.clone();
                                    async move {
                                        let rt = owner.upgrade().ok_or_else(|| {
                                            MonarrError::ModuleDisabled(ModuleId::Swarm)
                                        })?;
                                        rt.gate(ModuleId::Swarm)?;
                                        let guard = rt
                                            .transition_mutation_gate
                                            .clone()
                                            .try_read_owned()
                                            .map_err(|_| {
                                                MonarrError::Policy("Transition in progress".into())
                                            })?;
                                        rt.ensure_mutations_allowed("mycelium").await?;
                                        Ok(guard)
                                    }
                                })
                                .await;
                        }),
                    ));
                    let handle = swarm_bridge::spawn_auto_ingest_listener(
                        Arc::clone(&runtime.swarm),
                        runtime.db.clone(),
                        runtime.vault.clone(),
                        runtime.events.clone(),
                        runtime.core_cancel.child_token(),
                    );
                    core_tasks.push(("swarm_auto_ingest", handle));
                }
            }
        }

        runtime.core_tasks.lock().await.extend(core_tasks);

        Ok(runtime)
    }

    /// Reads `btn.api_key` from the encrypted vault (if present) and wires one shared
    /// `BtnJsonRpcClient` (150 calls/hour budget) into the indexer hub, Guardian live sync,
    /// Horizon new-series radar, and CrossSeed pre-2023 hash lookup without mutating `monarr.toml`.
    /// Preserves any existing BTN row in `native_indexers` instead of overwriting user rate limits.
    pub async fn wire_btn_secret(&self) -> Result<bool> {
        self.wire_btn_secret_inner(false).await
    }

    async fn wire_btn_secret_inner(&self, _warm_intel: bool) -> Result<bool> {
        let clear_downstream = || async {
            #[cfg(feature = "indexers")]
            {
                let _ = self.indexers.remove_runtime_indexer("btn-rpc").await;
                *self.btn_rpc.write().await = None;
            }
            #[cfg(feature = "guardian")]
            self.guardian.set_btn_rpc_client(None).await;
            #[cfg(feature = "horizon")]
            self.horizon.set_btn_rpc_client(None).await;
            #[cfg(feature = "crossseed")]
            self.crossseed.set_btn_rpc_client(None).await;
        };

        let Some(blob) = self.db.get_vault_secret_blob("btn.api_key").await? else {
            clear_downstream().await;
            return Ok(false);
        };
        let secret = self
            .vault
            .open("btn.api_key", &blob.ciphertext, &blob.nonce)?;
        if secret.expose_secret().trim().is_empty() {
            clear_downstream().await;
            return Ok(false);
        }

        #[cfg(feature = "indexers")]
        {
            const BTN_DEFAULT_RPM: u32 = 12;
            const BTN_DEFAULT_BURST: u32 = 10;

            let existing_row = self.db.list_native_indexers().await?.into_iter().find(|r| {
                r.id == "btn-rpc"
                    || r.preset_id
                        .as_deref()
                        .is_some_and(|p| p.eq_ignore_ascii_case("btn"))
                    || r.kind.eq_ignore_ascii_case("btn_json_rpc")
            });
            if let Some(row) = existing_row {
                let url = if row.url.trim().is_empty() {
                    "https://api.broadcasthe.net/".into()
                } else {
                    row.url
                };
                let btn_cfg = monarr_core::config::IndexerConfig {
                    id: row.id,
                    name: row.name,
                    kind: monarr_core::config::IndexerKind::BtnJsonRpc,
                    url,
                    api_key: Some(secret),
                    cookie: None,
                    enabled: row.enabled,
                    requests_per_minute: row.requests_per_minute,
                    burst: row.burst,
                    priority: row.priority,
                    categories: row.categories,
                    rss_interval_secs: None,
                    max_queries_per_hour: row.max_queries_per_hour,
                    interactive_reserve: row.interactive_reserve,
                    hunt_enabled: row.hunt_enabled,
                    proxy_url: None,
                    ignore_env_proxy: Some(true),
                    egress_group: None,
                    seed_ratio: row.seed_ratio,
                    seed_time_mins: row.seed_time_mins,
                    flaresolverr_enabled: false,
                    extra_params: row.extra_params,
                    ..Default::default()
                };
                self.indexers
                    .upsert_runtime_indexer_with_preset(
                        btn_cfg,
                        "native",
                        Some(row.privacy),
                        row.preset_id.clone(),
                        row.preset_id,
                    )
                    .await;
            } else {
                let btn_cfg = monarr_core::config::IndexerConfig {
                    id: "btn-rpc".into(),
                    name: "BroadcastheNet (JSON-RPC)".into(),
                    kind: monarr_core::config::IndexerKind::BtnJsonRpc,
                    url: "https://api.broadcasthe.net/".into(),
                    api_key: Some(secret),
                    cookie: None,
                    enabled: true,
                    requests_per_minute: BTN_DEFAULT_RPM,
                    burst: BTN_DEFAULT_BURST,
                    priority: 5,
                    categories: vec![5000],
                    rss_interval_secs: None,
                    max_queries_per_hour: Some(150),
                    interactive_reserve: Some(30),
                    hunt_enabled: true,
                    proxy_url: None,
                    ignore_env_proxy: Some(true),
                    egress_group: None,
                    ..Default::default()
                };
                self.indexers.upsert_runtime_indexer(btn_cfg).await;
            }
            let client = self.indexers.btn_rpc_client().ok_or_else(|| {
                MonarrError::Internal(
                    "btn-rpc runtime indexer did not register shared client".into(),
                )
            })?;
            *self.btn_rpc.write().await = Some(Arc::clone(&client));
            #[cfg(feature = "guardian")]
            self.guardian
                .set_btn_rpc_client(Some(Arc::clone(&client)))
                .await;
            #[cfg(feature = "horizon")]
            self.horizon
                .set_btn_rpc_client(Some(Arc::clone(&client)))
                .await;
            #[cfg(feature = "crossseed")]
            self.crossseed
                .set_btn_rpc_client(Some(Arc::clone(&client)))
                .await;
        }
        Ok(true)
    }

    pub(super) async fn open_vault_secret_opt(&self, key: &str) -> Result<Option<SecretString>> {
        let Some(blob) = self.db.get_vault_secret_blob(key).await? else {
            return Ok(None);
        };
        let secret = self.vault.open(key, &blob.ciphertext, &blob.nonce)?;
        if secret.expose_secret().trim().is_empty() {
            return Ok(None);
        }
        Ok(Some(secret))
    }

    pub(super) async fn slot_key_referenced_by_native_indexer(&self, key: &str) -> Result<bool> {
        let rows = self.db.list_native_indexers().await?;
        Ok(rows.iter().any(|r| {
            r.api_key_slot.as_deref() == Some(key)
                || r.api_user_slot.as_deref() == Some(key)
                || r.passkey_slot.as_deref() == Some(key)
                || r.cookie_slot.as_deref() == Some(key)
        }))
    }

    /// Reads `ptp.api_user` and `ptp.api_key` from the encrypted vault (if present) and
    /// hot-wires `ptp-native` into `IndexerHub` when no explicit DB `native_indexers`
    /// override exists for PassThePopcorn.
    pub async fn wire_ptp_secret(&self) -> Result<bool> {
        #[cfg(not(feature = "indexers"))]
        {
            Ok(false)
        }
        #[cfg(feature = "indexers")]
        {
            let native_rows = self.db.list_native_indexers().await?;
            if let Some(explicit) = native_rows
                .iter()
                .find(|r| r.id == "ptp-native" || r.preset_id.as_deref() == Some("ptp"))
            {
                if explicit.id != "ptp-native" {
                    let _ = self.indexers.remove_runtime_indexer("ptp-native").await;
                }
                return Ok(false);
            }

            let api_user = self.open_vault_secret_opt("ptp.api_user").await?;
            let api_key = self.open_vault_secret_opt("ptp.api_key").await?;
            let (Some(api_user), Some(api_key)) = (api_user, api_key) else {
                let _ = self.indexers.remove_runtime_indexer("ptp-native").await;
                return Ok(false);
            };

            let cfg = monarr_core::config::IndexerConfig {
                id: "ptp-native".into(),
                name: "PassThePopcorn".into(),
                kind: monarr_core::config::IndexerKind::Ptp,
                url: "https://passthepopcorn.me".into(),
                api_user: Some(api_user),
                api_key: Some(api_key),
                priority: 10,
                categories: vec![2000],
                requests_per_minute: 6,
                burst: 2,
                max_queries_per_hour: Some(150),
                interactive_reserve: Some(30),
                ignore_env_proxy: Some(true),
                ..Default::default()
            };
            self.indexers
                .upsert_runtime_indexer_with_meta(
                    cfg,
                    "vault",
                    Some("private".into()),
                    Some("PassThePopcorn".into()),
                )
                .await;
            Ok(true)
        }
    }

    /// Applies committed `native_indexers` rows to `IndexerHub`, opening any referenced
    /// vault credential slots strictly in memory.
    #[cfg(feature = "indexers")]
    pub(crate) async fn apply_native_indexer_rows(
        &self,
        rows: Vec<monarr_db::NativeIndexerRow>,
    ) -> usize {
        let bind_addr = self.config.read().await.web.bind_addr.trim().to_string();
        let mut loaded = 0usize;
        for row in rows {
            if let Err(err) = super::control_core::validate_indexer_target_url_for_bind(
                &row.url, &row.id, &bind_addr,
            )
            .await
            {
                warn!(
                    id = %row.id,
                    error = %err,
                    "skipping native indexer targeting monarr listener"
                );
                continue;
            }
            let kind = match parse_indexer_kind(&row.kind) {
                Ok(k) => k,
                Err(err) => {
                    warn!(
                        id = %row.id,
                        kind = %row.kind,
                        error = %err,
                        "skipping native indexer with unsupported kind"
                    );
                    continue;
                }
            };
            let api_key = self
                .open_slot_for_native(&row.id, row.api_key_slot.as_deref())
                .await;
            let api_user = self
                .open_slot_for_native(&row.id, row.api_user_slot.as_deref())
                .await;
            let passkey = self
                .open_slot_for_native(&row.id, row.passkey_slot.as_deref())
                .await;
            let cookie = self
                .open_slot_for_native(&row.id, row.cookie_slot.as_deref())
                .await;

            let cfg = monarr_core::config::IndexerConfig {
                id: row.id.clone(),
                name: row.name.clone(),
                kind,
                url: row.url.clone(),
                api_key,
                api_user,
                passkey,
                cookie,
                extra_params: row.extra_params.clone(),
                enabled: row.enabled,
                requests_per_minute: row.requests_per_minute,
                burst: row.burst,
                priority: row.priority,
                categories: row.categories.clone(),
                max_queries_per_hour: row.max_queries_per_hour,
                interactive_reserve: row.interactive_reserve,
                hunt_enabled: row.hunt_enabled,
                ignore_env_proxy: Some(row.privacy.eq_ignore_ascii_case("private")),
                seed_ratio: row.seed_ratio,
                seed_time_mins: row.seed_time_mins,
                flaresolverr_enabled: !monarr_indexers::flaresolverr::is_flaresolverr_forbidden(
                    kind, &row.url, &row.name,
                ) && row.flaresolverr_enabled,
                ..Default::default()
            };
            self.indexers
                .upsert_runtime_indexer_with_preset(
                    cfg,
                    "native",
                    Some(row.privacy.clone()),
                    row.preset_id.clone(),
                    row.preset_id.clone(),
                )
                .await;
            loaded += 1;
        }
        loaded
    }

    /// One-time idempotent upgrade for legacy untouched BTN `(rpm=2, burst=2)` rows
    /// to `(rpm=12, burst=10)` without changing `LATEST_SCHEMA_VERSION`.
    #[cfg(feature = "indexers")]
    async fn upgrade_legacy_btn_rate_defaults(&self) -> Result<()> {
        const MARKER_KEY: &str = "migration.btn_rate_defaults.v1";
        if self.db.get_kv(MARKER_KEY).await?.is_some() {
            return Ok(());
        }
        let now = chrono::Utc::now().to_rfc3339();
        let upgraded = self
            .db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(monarr_db::rusqlite::TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let existing: Option<String> = {
                    let mut stmt = tx
                        .prepare_cached("SELECT value_json FROM kv_settings WHERE key = ?1")
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    stmt.query_row(monarr_db::rusqlite::params![MARKER_KEY], |r| r.get(0))
                        .ok()
                };
                if existing.is_some() {
                    let _ = tx.rollback();
                    return Ok(0usize);
                }
                let count = tx
                    .execute(
                        "UPDATE native_indexers
                         SET requests_per_minute = 12, burst = 10, updated_at = ?1
                         WHERE (id = 'btn-rpc' OR lower(kind) = 'btn_json_rpc' OR lower(coalesce(preset_id, '')) = 'btn')
                           AND requests_per_minute = 2
                           AND burst = 2",
                        monarr_db::rusqlite::params![now],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Database::set_kv_tx(&tx, MARKER_KEY, &serde_json::json!(true))?;
                tx.commit()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(count)
            })
            .await?;
        if upgraded > 0 {
            tracing::info!(
                upgraded,
                "upgraded legacy BTN native_indexers rate defaults from 2/2 to 12/10"
            );
        }
        Ok(())
    }

    /// Loads persisted `native_indexers` rows from SQLite, opens any referenced vault
    /// credential slots strictly in memory, and upserts them into `IndexerHub`.
    pub async fn load_native_indexers_from_db(&self) -> Result<usize> {
        #[cfg(not(feature = "indexers"))]
        {
            Ok(0)
        }
        #[cfg(feature = "indexers")]
        {
            self.upgrade_legacy_btn_rate_defaults().await?;
            let rows = self.db.list_native_indexers().await?;
            Ok(self.apply_native_indexer_rows(rows).await)
        }
    }

    #[cfg(feature = "indexers")]
    pub(super) async fn open_slot_for_native(
        &self,
        indexer_id: &str,
        slot: Option<&str>,
    ) -> Option<SecretString> {
        let slot = slot?.trim();
        if slot.is_empty() {
            return None;
        }
        match self.open_vault_secret_opt(slot).await {
            Ok(val) => val,
            Err(err) => {
                warn!(
                    indexer_id = %indexer_id,
                    slot = %slot,
                    error = %err,
                    "failed opening vault secret slot for native indexer"
                );
                None
            }
        }
    }

    pub async fn configured_scan_roots(&self) -> Vec<std::path::PathBuf> {
        let cfg = self.config.read().await;
        let mut roots = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let media_roots = if cfg.storage.media_roots.is_empty() {
            &cfg.media.discovery_roots
        } else {
            &cfg.storage.media_roots
        };
        for p in media_roots.iter().chain(cfg.storage.download_roots.iter()) {
            if seen.insert(p.clone()) {
                roots.push(p.clone());
            }
        }
        roots
    }

    pub(super) fn ensure_settings_ready(&self) -> Result<()> {
        if self
            .settings_recovery_required
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return Err(MonarrError::Policy(
                control_core::SETTINGS_RECOVERY_MESSAGE.into(),
            ));
        }
        Ok(())
    }

    pub(crate) async fn ensure_mutations_allowed(&self, action: &str) -> Result<()> {
        self.ensure_settings_ready()?;
        if self.config.read().await.general.lock_runtime_mutations {
            return Err(MonarrError::Policy(format!(
                "runtime mutations are locked in config; '{action}' refused"
            )));
        }
        self.enforce_production_writer_fence(action, None).await?;
        Ok(())
    }

    pub(super) async fn ensure_mutations_allowed_for_kind(
        &self,
        kind: MediaKind,
        action: &str,
    ) -> Result<()> {
        self.ensure_settings_ready()?;
        self.config
            .read()
            .await
            .general
            .mutation_policy()
            .ensure_allowed(kind, action)?;
        self.enforce_production_writer_fence(action, Some(kind))
            .await?;
        Ok(())
    }

    #[allow(dead_code)]
    pub(super) async fn ensure_tv_mutations_allowed(&self, action: &str) -> Result<()> {
        self.ensure_mutations_allowed_for_kind(MediaKind::Tv, action)
            .await
    }

    #[allow(dead_code)]
    pub(super) async fn ensure_movie_mutations_allowed(&self, action: &str) -> Result<()> {
        self.ensure_mutations_allowed_for_kind(MediaKind::Movie, action)
            .await
    }

    pub(super) async fn ensure_item_mutations_allowed(
        &self,
        item_id: &str,
        action: &str,
    ) -> Result<()> {
        let kind_opt = self
            .db
            .get_catalog_item(item_id)
            .await
            .ok()
            .flatten()
            .map(|i| i.kind);
        if let Some(kind) = kind_opt {
            self.ensure_mutations_allowed_for_kind(kind, action).await
        } else {
            self.ensure_mutations_allowed(action).await
        }
    }
}

pub(super) fn default_module_restart_policy() -> monarr_kernel::ModuleRestartPolicy {
    monarr_kernel::ModuleRestartPolicy::bounded_default()
}

#[cfg(any(feature = "mediaserver", feature = "guardian"))]
pub(super) fn collect_mediaserver_allowed_roots(cfg: &MonarrConfig) -> Vec<std::path::PathBuf> {
    let mut roots = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for p in cfg
        .storage
        .media_roots
        .iter()
        .chain(cfg.media.discovery_roots.iter())
        .chain(cfg.arr.live_tv.dvr_output_dir.iter())
        .chain(cfg.arr.live_tv.vod_download_dir.iter())
        .chain([
            &cfg.media.tv_root,
            &cfg.media.movie_root,
            &cfg.media.music_root,
            &cfg.media.book_root,
        ])
    {
        if !p.as_os_str().is_empty() && seen.insert(p.clone()) {
            roots.push(p.clone());
        }
    }
    roots
}

#[cfg(feature = "mediaserver")]
fn normalize_feed_root(root: &std::path::Path) -> Option<std::path::PathBuf> {
    use std::path::Component;

    let raw = root.to_str()?;
    if raw.is_empty() {
        return None;
    }
    let inspect = if root.is_absolute() {
        raw
    } else {
        let stripped = raw
            .strip_prefix("./")
            .or_else(|| {
                if cfg!(windows) {
                    raw.strip_prefix(".\\")
                } else {
                    None
                }
            })
            .unwrap_or(raw);
        if stripped.is_empty() || stripped.starts_with(std::path::is_separator) {
            return None;
        }
        stripped
    };
    if inspect
        .split(std::path::is_separator)
        .any(|seg| seg == "." || seg == "..")
    {
        return None;
    }
    let resolved = if root.is_absolute() {
        root.to_path_buf()
    } else {
        std::env::current_dir().ok()?.join(inspect)
    };
    if resolved.parent().is_none()
        || resolved
            .components()
            .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
    {
        return None;
    }
    Some(resolved)
}

#[cfg(feature = "mediaserver")]
pub(super) fn collect_mediaserver_feed_roots(cfg: &MonarrConfig) -> Vec<std::path::PathBuf> {
    let mut roots = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for raw in
        std::iter::once(&cfg.arr.feeds.root_path).chain(cfg.arr.feeds.allowed_output_roots.iter())
    {
        if let Some(resolved) = normalize_feed_root(raw) {
            if seen.insert(resolved.clone()) {
                roots.push(resolved);
            }
        }
    }
    roots
}

#[cfg(feature = "mediaserver")]
pub(super) fn build_mediaserver_feed_access_policy(
    shared_cfg: &Arc<RwLock<MonarrConfig>>,
    registry: &ModuleRegistry,
) -> impl Fn() -> Option<Vec<std::path::PathBuf>> + Send + Sync + 'static {
    let cfg_weak = Arc::downgrade(shared_cfg);
    let feeds_enabled = registry.enabled_predicate(ModuleId::MediaFeeds);
    move || {
        if !cfg!(feature = "media-feeds") || !feeds_enabled() {
            return None;
        }
        let cfg_arc = cfg_weak.upgrade()?;
        let cfg = cfg_arc.try_read().ok()?;
        Some(collect_mediaserver_feed_roots(&cfg))
    }
}

#[cfg(all(
    unix,
    feature = "reader-check",
    feature = "media-illustrated",
    feature = "mediaserver"
))]
pub(super) fn build_mediaserver_reader_pages_access_policy(
    shared_cfg: &Arc<RwLock<MonarrConfig>>,
    registry: &ModuleRegistry,
) -> impl Fn() -> bool + Send + Sync + 'static {
    let cfg_weak = Arc::downgrade(shared_cfg);
    let illustrated_enabled = registry.enabled_predicate(ModuleId::MediaIllustrated);
    let mediaserver_enabled = registry.enabled_predicate(ModuleId::MediaServer);
    move || {
        if !illustrated_enabled() || !mediaserver_enabled() {
            return false;
        }
        let Some(cfg_arc) = cfg_weak.upgrade() else {
            return false;
        };
        let Ok(cfg) = cfg_arc.try_read() else {
            return false;
        };
        cfg.modules.is_enabled(ModuleId::MediaIllustrated)
            && cfg.modules.is_enabled(ModuleId::MediaServer)
    }
}

pub(super) async fn resolve_secret_string_placeholder(
    db: &Database,
    vault: &SecretVault,
    field: &mut SecretString,
) -> bool {
    let raw = field.expose_secret().trim().to_string();
    let Some(key_raw) = raw
        .strip_prefix("${secret:")
        .and_then(|rest| rest.strip_suffix('}'))
    else {
        return false;
    };
    let Ok(key) = validate_secret_key(key_raw) else {
        warn!(
            placeholder = %key_raw,
            "invalid vault secret placeholder key in config; clearing placeholder"
        );
        *field = SecretString::new(String::new());
        return true;
    };
    match db.get_vault_secret_blob(&key).await {
        Ok(Some(blob)) => match vault.open(&key, &blob.ciphertext, &blob.nonce) {
            Ok(secret) => *field = secret,
            Err(err) => {
                warn!(key = %key, error = %err, "failed decrypting vault placeholder; clearing");
                *field = SecretString::new(String::new());
            }
        },
        Ok(None) => {
            warn!(
                key = %key,
                "vault secret referenced in config is not set yet; clearing placeholder"
            );
            *field = SecretString::new(String::new());
        }
        Err(err) => {
            warn!(key = %key, error = %err, "failed reading vault placeholder from DB; clearing");
            *field = SecretString::new(String::new());
        }
    }
    true
}

pub(super) async fn resolve_opt_secret_placeholder(
    db: &Database,
    vault: &SecretVault,
    field: &mut Option<SecretString>,
) {
    let clear_none = if let Some(ref mut s) = field {
        let was_template = resolve_secret_string_placeholder(db, vault, s).await;
        was_template && s.expose_secret().trim().is_empty()
    } else {
        false
    };
    if clear_none {
        *field = None;
    }
}

/// Fail closed in `Serve` mode whenever an inbound authentication field carries a `${secret:*}`
/// placeholder whose Vault slot is invalid, absent, or unreadable under the active Vault key.
pub(super) async fn validate_inbound_auth_vault_placeholders(
    db: &Database,
    vault: &SecretVault,
    cfg: &MonarrConfig,
) -> Result<()> {
    let inbound_fields: &[(&str, &Option<SecretString>)] = &[
        ("web.auth_token", &cfg.web.auth_token),
        ("mcp.auth_token", &cfg.mcp.auth_token),
        ("web.sonarr_compat_api_key", &cfg.web.sonarr_compat_api_key),
        ("web.radarr_compat_api_key", &cfg.web.radarr_compat_api_key),
        ("web.lidarr_compat_api_key", &cfg.web.lidarr_compat_api_key),
        ("web.usenet_compat.api_key", &cfg.web.usenet_compat.api_key),
        ("web.seerr_compat_api_key", &cfg.web.seerr_compat_api_key),
        ("web.torznab_api_key", &cfg.web.torznab_api_key),
        ("crossseed.webhook_secret", &cfg.crossseed.webhook_secret),
    ];
    for &(field_name, opt) in inbound_fields {
        let Some(secret) = opt.as_ref() else {
            continue;
        };
        let raw = secret.expose_secret().trim();
        let Some(after_prefix) = raw.strip_prefix("${secret:") else {
            continue;
        };
        let Some(key_raw) = after_prefix.strip_suffix('}') else {
            return Err(MonarrError::Config(format!(
                "malformed vault secret placeholder on inbound auth field '{field_name}'"
            )));
        };
        let key = validate_secret_key(key_raw).map_err(|e| {
            MonarrError::Config(format!(
                "invalid vault secret key '{key_raw}' on inbound auth field '{field_name}': {e}"
            ))
        })?;
        let blob = db
            .get_vault_secret_blob(&key)
            .await
            .map_err(|e| {
                MonarrError::Config(format!(
                    "failed reading vault secret '{key}' for inbound auth field '{field_name}': {e}"
                ))
            })?
            .ok_or_else(|| {
                MonarrError::Config(format!(
                    "inbound auth field '{field_name}' references missing vault secret '{key}'"
                ))
            })?;
        let opened = vault
            .open(&key, &blob.ciphertext, &blob.nonce)
            .map_err(|e| {
                MonarrError::Config(format!(
                    "failed decrypting vault secret '{key}' for inbound auth field '{field_name}': {e}"
                ))
            })?;
        if opened.expose_secret().trim().is_empty() {
            return Err(MonarrError::Config(format!(
                "vault secret '{key}' for inbound auth field '{field_name}' decrypted to an empty credential"
            )));
        }
    }
    Ok(())
}

/// Only hand off setup when an admin has a sign-in method on this server.
/// Password login is independent of the portal. A Plex PIN needs both gates.
pub(super) async fn admin_sign_in_available(db: &Database, cfg: &MonarrConfig) -> Result<bool> {
    if !cfg!(feature = "requests") {
        return Ok(false);
    }
    let plex = cfg!(feature = "plex")
        && cfg.web.enable_requests_portal
        && cfg.modules.is_enabled(ModuleId::Plex);
    db.has_sign_in_capable_admin(plex).await
}

/// Start native setup on an empty install. Until an admin takes over, only
/// resume a bootstrap file that this database previously used for setup.
#[cfg_attr(any(test, not(feature = "web")), allow(dead_code))]
pub(super) async fn ensure_first_boot_auth_token(
    db: &Database,
    data_dir: &std::path::Path,
    cfg: &mut MonarrConfig,
) -> Result<Option<std::path::PathBuf>> {
    // A fingerprint binds ongoing setup to this file without saving a second
    // bearer credential. A false marker keeps a retired file retired, even
    // if all accounts are later removed. No marker means a legacy install.
    const MARKER: &str = "runtime:native_bootstrap_token";
    let token_path = data_dir.join("bootstrap.token");
    let state = db.get_kv(MARKER).await?;
    let previous = state.as_ref().and_then(Value::as_str);
    let managed = cfg.web.auth_token.as_ref().is_some_and(|t| !t.is_empty())
        || cfg.web.auth_bypass_local_lan
        || cfg.web.allow_unauthenticated_non_loopback;
    let has_users = !managed
        && db
            .with_conn(|conn| {
                conn.query_row("SELECT EXISTS(SELECT 1 FROM users)", [], |row| {
                    row.get::<_, bool>(0)
                })
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await?;
    if managed || (has_users && (previous.is_none() || admin_sign_in_available(db, cfg).await?)) {
        if previous.is_some() || (state.is_none() && token_path.is_file()) {
            db.set_kv(MARKER, &Value::Bool(false)).await?;
        }
        return Ok(None);
    }

    std::fs::create_dir_all(data_dir)?;
    if let Ok(meta) = std::fs::symlink_metadata(&token_path) {
        if meta.file_type().is_symlink() {
            return Err(MonarrError::Config(format!(
                "refusing symlink at bootstrap token path '{}'",
                token_path.display()
            )));
        }
    }

    let existing = if token_path.is_file() {
        #[cfg(unix)]
        {
            use std::io::Read as _;
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            let mut f = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
                .open(&token_path)?;
            let mode = f.metadata()?.permissions().mode() & 0o777;
            if mode & 0o077 != 0 {
                return Err(MonarrError::Config(format!(
                    "bootstrap token '{}' has permissive mode {mode:03o}; restrict to 0600",
                    token_path.display()
                )));
            }
            let mut raw = String::new();
            f.read_to_string(&mut raw)?;
            Some(raw.trim().to_string()).filter(|s| !s.is_empty())
        }
        #[cfg(not(unix))]
        {
            std::fs::read_to_string(&token_path)
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        }
    } else {
        None
    };

    let fingerprint = |token: &str| {
        hex::encode(ring::digest::digest(
            &ring::digest::SHA256,
            token.as_bytes(),
        ))
    };
    let token = if let Some(tok) = existing {
        if state.is_some() && previous != Some(fingerprint(&tok).as_str()) {
            if previous.is_some() {
                db.set_kv(MARKER, &Value::Bool(false)).await?;
            }
            return Err(MonarrError::Config(
                "bootstrap.token was retired or changed. Set web.auth_token explicitly, or remove the old file on an empty installation to start fresh.".into(),
            ));
        }
        tracing::info!(
            token_file = %token_path.display(),
            "loaded first-boot web auth token from bootstrap.token"
        );
        tok
    } else if has_users {
        // Removing the file ends bootstrap. Never mint a new token over existing users.
        db.set_kv(MARKER, &Value::Bool(false)).await?;
        return Ok(None);
    } else {
        let mut raw_bytes = [0u8; 32];
        let u1 = uuid::Uuid::new_v4();
        let u2 = uuid::Uuid::new_v4();
        raw_bytes[..16].copy_from_slice(u1.as_bytes());
        raw_bytes[16..].copy_from_slice(u2.as_bytes());
        let generated = hex::encode(raw_bytes);
        #[cfg(unix)]
        {
            use std::io::Write as _;
            use std::os::unix::fs::OpenOptionsExt;
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
                .open(&token_path)?;
            writeln!(f, "{generated}")?;
            f.sync_all()?;
        }
        #[cfg(not(unix))]
        {
            std::fs::write(&token_path, format!("{generated}\n"))?;
        }
        tracing::info!(
            token_file = %token_path.display(),
            "NOTICE: generated first-boot Monarr auth token (mode 0600); use it to sign in or set web.auth_token"
        );
        generated
    };
    let active = fingerprint(&token);
    if previous != Some(active.as_str()) {
        db.set_kv(MARKER, &Value::String(active)).await?;
    }
    cfg.web.auth_token = Some(SecretString::new(token));
    Ok(Some(token_path))
}

#[cfg(feature = "mcp")]
struct HttpMcpOperatorApprovalGate;

#[cfg(feature = "mcp")]
#[async_trait::async_trait]
impl monarr_mcp::RemoteApprovalGate for HttpMcpOperatorApprovalGate {
    fn applies_to_stdio(&self) -> bool {
        false
    }

    fn allow_dedicated_http_operator(&self) -> bool {
        true
    }

    async fn request_or_verify_approval(
        &self,
        req: monarr_mcp::RemoteApprovalCheck,
    ) -> Result<monarr_mcp::RemoteApprovalVerdict> {
        Ok(monarr_mcp::RemoteApprovalVerdict::Pending {
            payload: json!({
                "remote_approval_required": true,
                "confirmation_required": true,
                "dry_run": true,
                "tool": req.tool,
                "planned_action": req.action_desc,
                "message": "Destructive MCP mutations over HTTP require a dedicated [mcp].auth_token operator credential or local owner stdio session."
            }),
        })
    }
}

pub(super) fn decode_vault_key_env(raw: &str) -> Result<monarr_core::Zeroizing<[u8; 32]>> {
    use base64::Engine as _;
    if raw.len() == 64 && raw.chars().all(|c| c.is_ascii_hexdigit()) {
        let bytes = monarr_core::Zeroizing::new(
            hex::decode(raw)
                .map_err(|e| MonarrError::Config(format!("invalid hex MONARR_VAULT_KEY: {e}")))?,
        );
        if bytes.len() == 32 {
            let mut out = monarr_core::Zeroizing::new([0u8; 32]);
            out.copy_from_slice(&bytes);
            return Ok(out);
        }
    }
    if let Ok(bytes) = base64::engine::general_purpose::STANDARD
        .decode(raw)
        .map(monarr_core::Zeroizing::new)
    {
        if bytes.len() == 32 {
            let mut out = monarr_core::Zeroizing::new([0u8; 32]);
            out.copy_from_slice(&bytes);
            return Ok(out);
        }
    }
    Err(MonarrError::Config(
        "MONARR_VAULT_KEY must be 64 hex chars (32 bytes) or 32-byte base64".into(),
    ))
}

/// Load or initialize the persistent vault master key.
/// Fails loudly when an explicit `MONARR_VAULT_KEY_FILE` or `MONARR_VAULT_KEY` fails,
/// never silently falling back to an ephemeral process key.
pub(crate) fn init_persistent_vault(
    data_dir: &std::path::Path,
    vault_key_file_env: Option<&str>,
    vault_key_env: Option<&str>,
) -> Result<(SecretVault, &'static str)> {
    if let Some(raw_path) = vault_key_file_env.map(str::trim).filter(|s| !s.is_empty()) {
        let vault =
            SecretVault::load_from_key_file(std::path::Path::new(raw_path)).map_err(|err| {
                MonarrError::Config(format!(
                    "explicit MONARR_VAULT_KEY_FILE '{raw_path}' failed to load: {err}"
                ))
            })?;
        return Ok((vault, "env:MONARR_VAULT_KEY_FILE"));
    }
    if let Some(raw_key) = vault_key_env.map(str::trim).filter(|s| !s.is_empty()) {
        let decoded = decode_vault_key_env(raw_key)?;
        let vault = SecretVault::from_raw_key(*decoded);
        return Ok((vault, "env:MONARR_VAULT_KEY"));
    }
    let hidden_path = SecretVault::key_path_for(data_dir);
    let plain_path = data_dir.join("vault.key");
    let vault = if std::fs::symlink_metadata(&hidden_path).is_err()
        && std::fs::symlink_metadata(&plain_path).is_ok()
    {
        SecretVault::load_or_init_at_path(&plain_path)?
    } else {
        SecretVault::load_or_init_at_path(&hidden_path)?
    };
    Ok((vault, "data_dir"))
}

/// Compatibility bridge for deployments running against a hash-locked TOML
/// where `[web]` sets `assistant_allow_ui_merge = true` while omitting `assistant_url`,
/// `assistant_auto_triage`, and `tv_gateway_url` for local `127.0.0.1:8788` / `:8765` sidecars.
pub(super) fn bridge_mediacenter_sidecar_defaults(web: &mut monarr_core::config::WebConfig) {
    if web.assistant_allow_ui_merge {
        if web.assistant_url.is_none() {
            web.assistant_url = Some("http://127.0.0.1:8788".to_string());
            web.assistant_auto_triage = true;
        }
        if web.tv_gateway_url.is_none() {
            web.tv_gateway_url = Some("http://127.0.0.1:8765".to_string());
        }
    }
}

pub(super) async fn resolve_config_vault_placeholders(
    db: &Database,
    vault: &SecretVault,
    cfg: &mut MonarrConfig,
) {
    for srv in &mut cfg.usenet.servers {
        if let Some(ref mut pw) = srv.password {
            let raw = pw.expose_secret().trim().to_string();
            if let Some(key_raw) = raw
                .strip_prefix("${secret:")
                .and_then(|rest| rest.strip_suffix('}'))
            {
                let Ok(key) = validate_secret_key(key_raw) else {
                    warn!(
                        "invalid vault secret placeholder key in NNTP config; clearing placeholder"
                    );
                    *pw = SecretString::new(String::new());
                    continue;
                };
                if monarr_core::reserved_usenet_archive_key(&key) {
                    warn!(
                        key = %key,
                        "reserved archive vault key cannot be used for NNTP server; clearing placeholder"
                    );
                    *pw = SecretString::new(String::new());
                    continue;
                }
                resolve_secret_string_placeholder(db, vault, pw).await;
            }
        }
    }
    for src in &mut cfg.arr_sync {
        if matches!(
            src.kind,
            ArrAppKind::Sonarr | ArrAppKind::Radarr | ArrAppKind::Prowlarr
        ) {
            continue;
        }
        resolve_secret_string_placeholder(db, vault, &mut src.api_key).await;
    }
    for idx in &mut cfg.indexers {
        resolve_opt_secret_placeholder(db, vault, &mut idx.api_key).await;
        resolve_opt_secret_placeholder(db, vault, &mut idx.api_user).await;
        resolve_opt_secret_placeholder(db, vault, &mut idx.passkey).await;
        resolve_opt_secret_placeholder(db, vault, &mut idx.cookie).await;
    }
    if let Some(ref mut qb) = cfg.clients.qbittorrent {
        resolve_secret_string_placeholder(db, vault, &mut qb.password).await;
        resolve_opt_secret_placeholder(db, vault, &mut qb.api_key).await;
    }
    for qb in &mut cfg.clients.qbittorrent_instances {
        resolve_secret_string_placeholder(db, vault, &mut qb.password).await;
        resolve_opt_secret_placeholder(db, vault, &mut qb.api_key).await;
    }
    if let Some(ref mut tr) = cfg.clients.transmission {
        resolve_opt_secret_placeholder(db, vault, &mut tr.password).await;
    }
    for row in &mut cfg.clients.transmission_instances {
        resolve_opt_secret_placeholder(db, vault, &mut row.config.password).await;
    }
    resolve_opt_secret_placeholder(db, vault, &mut cfg.media.plex_token).await;
    resolve_opt_secret_placeholder(db, vault, &mut cfg.media.tmdb_api_key).await;
    resolve_opt_secret_placeholder(db, vault, &mut cfg.media.tvdb_api_key).await;
    resolve_opt_secret_placeholder(db, vault, &mut cfg.media.opensubtitles_api_key).await;
    resolve_opt_secret_placeholder(db, vault, &mut cfg.plex.token).await;
    resolve_opt_secret_placeholder(db, vault, &mut cfg.web.auth_token).await;
    resolve_opt_secret_placeholder(db, vault, &mut cfg.web.sonarr_compat_api_key).await;
    resolve_opt_secret_placeholder(db, vault, &mut cfg.web.radarr_compat_api_key).await;
    resolve_opt_secret_placeholder(db, vault, &mut cfg.web.lidarr_compat_api_key).await;
    resolve_opt_secret_placeholder(db, vault, &mut cfg.web.usenet_compat.api_key).await;
    resolve_opt_secret_placeholder(db, vault, &mut cfg.web.seerr_compat_api_key).await;
    resolve_opt_secret_placeholder(db, vault, &mut cfg.web.torznab_api_key).await;
    resolve_opt_secret_placeholder(db, vault, &mut cfg.mcp.auth_token).await;
    for net in &mut cfg.racer.irc_networks {
        resolve_opt_secret_placeholder(db, vault, &mut net.nickserv_password).await;
        resolve_opt_secret_placeholder(db, vault, &mut net.sasl_password).await;
        resolve_opt_secret_placeholder(db, vault, &mut net.invite_command).await;
    }
    resolve_opt_secret_placeholder(db, vault, &mut cfg.crossseed.webhook_secret).await;
    resolve_opt_secret_placeholder(db, vault, &mut cfg.racer.irc_bridge.password).await;
    resolve_secret_string_placeholder(db, vault, &mut cfg.arr.feeds.oauth.client_secret).await;
    resolve_opt_secret_placeholder(db, vault, &mut cfg.horizon.curator.api_key).await;
    resolve_opt_secret_placeholder(db, vault, &mut cfg.email.password).await;
    resolve_opt_secret_placeholder(db, vault, &mut cfg.email.muddlemail_provision_token).await;
    for ch in &mut cfg.arr.notifications.channels {
        resolve_opt_secret_placeholder(db, vault, &mut ch.webhook_secret).await;
    }
}

#[cfg(all(unix, feature = "reader-check"))]
#[cfg_attr(not(feature = "media-library"), allow(dead_code))]
fn validate_reader_source_with_child(
    source: &std::path::Path,
) -> Result<monarr_core::ReaderValidationProof> {
    let manifest = crate::reader_check::run(source)
        .map_err(|_| MonarrError::Policy("offline reader validation failed".into()))?;
    extract_validated_reader_proof(source, &manifest)
}

#[cfg(not(all(unix, feature = "reader-check")))]
#[cfg_attr(not(feature = "media-library"), allow(dead_code))]
fn validate_reader_source_with_child(
    _source: &std::path::Path,
) -> Result<monarr_core::ReaderValidationProof> {
    Err(MonarrError::Policy(
        "offline reader validation is not supported in this build".into(),
    ))
}

#[allow(dead_code)]
#[derive(serde::Deserialize)]
struct RawWorkerReaderPage {
    page_index: u32,
    width: u32,
    height: u32,
    encoded_sha256: String,
    rgba_sha256: String,
}

#[allow(dead_code)]
fn expected_reader_kind(source: &std::path::Path) -> Result<&'static str> {
    let ext = source
        .extension()
        .and_then(|e| e.to_str())
        .ok_or_else(|| MonarrError::Policy("offline reader validation failed".into()))?;
    if ext.eq_ignore_ascii_case("cbz") {
        Ok("cbz")
    } else if ext.eq_ignore_ascii_case("epub") {
        Ok("epub")
    } else {
        Err(MonarrError::Policy(
            "offline reader validation failed".into(),
        ))
    }
}

#[allow(dead_code)]
fn extract_validated_reader_proof(
    source: &std::path::Path,
    manifest: &Value,
) -> Result<monarr_core::ReaderValidationProof> {
    let expected_kind = expected_reader_kind(source)?;
    let source_sha256 = extract_validated_source_sha256(manifest)?;
    let obj = manifest
        .as_object()
        .ok_or_else(|| MonarrError::Policy("offline reader validation failed".into()))?;
    let declared_kind = obj
        .get("kind")
        .and_then(Value::as_str)
        .ok_or_else(|| MonarrError::Policy("offline reader validation failed".into()))?;
    if !declared_kind.eq_ignore_ascii_case(expected_kind) {
        return Err(MonarrError::Policy(
            "offline reader validation failed".into(),
        ));
    }

    let (pages, comic_info) = if expected_kind == "cbz" {
        let page_count = obj
            .get("page_count")
            .and_then(Value::as_u64)
            .ok_or_else(|| MonarrError::Policy("offline reader validation failed".into()))?;
        let pages_arr = obj
            .get("pages")
            .and_then(Value::as_array)
            .ok_or_else(|| MonarrError::Policy("offline reader validation failed".into()))?;
        if pages_arr.is_empty() || pages_arr.len() > 2_048 || page_count != pages_arr.len() as u64 {
            return Err(MonarrError::Policy(
                "offline reader validation failed".into(),
            ));
        }
        if let Some(declared_val) = obj.get("declared_page_count") {
            let declared = declared_val
                .as_u64()
                .ok_or_else(|| MonarrError::Policy("offline reader validation failed".into()))?;
            if declared != pages_arr.len() as u64 {
                return Err(MonarrError::Policy(
                    "offline reader validation failed".into(),
                ));
            }
        }
        let mut parsed_pages = Vec::with_capacity(pages_arr.len());
        for entry in pages_arr {
            let raw: RawWorkerReaderPage = serde_json::from_value(entry.clone())
                .map_err(|_| MonarrError::Policy("offline reader validation failed".into()))?;
            parsed_pages.push(monarr_core::VerifiedReaderPage {
                page_index: raw.page_index,
                width: raw.width,
                height: raw.height,
                encoded_sha256: raw.encoded_sha256,
                rgba_sha256: raw.rgba_sha256,
            });
        }
        let parsed_comic_info = if let Some(comic_info_val) = obj.get("comic_info") {
            if !comic_info_val.is_object() {
                return Err(MonarrError::Policy(
                    "offline reader validation failed".into(),
                ));
            }
            let info: monarr_core::reader_proof::ComicInfoIdentity =
                serde_json::from_value(comic_info_val.clone())
                    .map_err(|_| MonarrError::Policy("offline reader validation failed".into()))?;
            if info.series.is_none()
                && info.number.is_none()
                && info.volume.is_none()
                && info.language_iso.is_none()
            {
                return Err(MonarrError::Policy(
                    "offline reader validation failed".into(),
                ));
            }
            info.validate()
                .map_err(|_| MonarrError::Policy("offline reader validation failed".into()))?;
            Some(info)
        } else {
            None
        };
        (Some(parsed_pages), parsed_comic_info)
    } else {
        if obj.contains_key("comic_info") {
            return Err(MonarrError::Policy(
                "offline reader validation failed".into(),
            ));
        }
        (None, None)
    };

    let proof = monarr_core::ReaderValidationProof {
        source_sha256,
        pages,
        comic_info,
    };
    proof
        .validate()
        .map_err(|_| MonarrError::Policy("offline reader validation failed".into()))?;
    Ok(proof)
}

#[cfg_attr(not(feature = "media-library"), allow(dead_code))]
fn extract_validated_source_sha256(manifest: &Value) -> Result<String> {
    let obj = manifest
        .as_object()
        .ok_or_else(|| MonarrError::Policy("offline reader validation failed".into()))?;
    if obj.get("ok").and_then(Value::as_bool) != Some(true)
        || obj.get("read_only").and_then(Value::as_bool) != Some(true)
        || obj.get("offline").and_then(Value::as_bool) != Some(true)
    {
        return Err(MonarrError::Policy(
            "offline reader validation failed".into(),
        ));
    }
    let sha256 = obj
        .get("source_sha256")
        .and_then(Value::as_str)
        .ok_or_else(|| MonarrError::Policy("offline reader validation failed".into()))?;
    if sha256.len() != 64
        || !sha256
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(MonarrError::Policy(
            "offline reader validation failed".into(),
        ));
    }
    Ok(sha256.to_string())
}

#[cfg(any(
    feature = "guardian",
    feature = "retention",
    feature = "policy-sync",
    feature = "crossseed"
))]
struct RuntimeScheduledWriteGate {
    owner: ModuleId,
    runtime: Arc<std::sync::OnceLock<std::sync::Weak<MonarrRuntime>>>,
    cancel: CancellationToken,
}

#[cfg(any(
    feature = "guardian",
    feature = "retention",
    feature = "policy-sync",
    feature = "crossseed"
))]
impl monarr_core::ScheduledWriteGate for RuntimeScheduledWriteGate {
    fn hold_transition(
        &self,
        action: &str,
    ) -> Result<Option<tokio::sync::OwnedRwLockReadGuard<()>>> {
        self.runtime
            .get()
            .and_then(std::sync::Weak::upgrade)
            .ok_or_else(|| MonarrError::Policy("scheduled writer unavailable".into()))?
            .try_acquire_transition_read_gate(action)
            .map(Some)
    }

    fn check_write_authority<'a>(
        &'a self,
        action: &'a str,
        kind: Option<MediaKind>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>> {
        Box::pin(async move {
            if self.cancel.is_cancelled() {
                return Err(MonarrError::Policy(format!(
                    "scheduled write '{action}' held: runtime shutdown in progress"
                )));
            }
            let rt = self
                .runtime
                .get()
                .and_then(std::sync::Weak::upgrade)
                .ok_or_else(|| {
                    MonarrError::Policy(format!(
                        "scheduled write '{action}' held: runtime authority unavailable"
                    ))
                })?;
            rt.gate(self.owner)?;
            match kind {
                Some(k) => rt.ensure_mutations_allowed_for_kind(k, action).await?,
                None => rt.ensure_mutations_allowed(action).await?,
            }
            // The independent fence observer can take long enough for a
            // concurrent module stop or shutdown to revoke permission.
            if self.cancel.is_cancelled() {
                return Err(MonarrError::Policy("scheduled writer shutting down".into()));
            }
            rt.gate(self.owner)
        })
    }
}

#[cfg(feature = "racer")]
struct RuntimeRacerAcquisitionPolicy {
    runtime: Arc<std::sync::OnceLock<std::sync::Weak<MonarrRuntime>>>,
    cancel: CancellationToken,
}

#[cfg(feature = "racer")]
impl RuntimeRacerAcquisitionPolicy {
    fn runtime(&self) -> Result<Arc<MonarrRuntime>> {
        if self.cancel.is_cancelled() {
            return Err(MonarrError::Policy(
                "dispatch held: runtime shutdown in progress".into(),
            ));
        }
        self.runtime
            .get()
            .and_then(std::sync::Weak::upgrade)
            .ok_or_else(|| MonarrError::Policy("dispatch held: runtime is shutting down".into()))
    }
}

#[cfg(feature = "racer")]
#[async_trait]
impl monarr_racer::RacerRuntimePolicy for RuntimeRacerAcquisitionPolicy {
    fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }

    async fn check_dispatch_allowed(
        &self,
        req: &monarr_racer::RacerPolicyCheckRequest,
    ) -> Result<()> {
        let rt = self.runtime()?;
        rt.enforce_production_writer_fence("racer_dispatch", None)
            .await?;
        if !rt.registry.is_enabled_sync(ModuleId::Racer) {
            return Err(MonarrError::ModuleDisabled(ModuleId::Racer));
        }
        if rt.config.read().await.general.lock_runtime_mutations {
            return Err(MonarrError::Policy(
                "dispatch held: runtime mutations locked".into(),
            ));
        }
        if rt.racer.is_kill_switched() {
            return Err(MonarrError::Policy(
                "dispatch held: racer kill-switch active".into(),
            ));
        }
        if rt.racer.is_listen_only() || rt.racer_store.get_listen_only(false).await? {
            return Err(MonarrError::Policy(
                "dispatch held: listen-only mode enabled".into(),
            ));
        }
        if rt
            .racer_store
            .is_release_blocklisted(
                req.info_hash.as_deref(),
                req.canonical_release_key.as_deref(),
                req.source_locator_key.as_deref(),
                &req.title,
            )
            .await?
        {
            return Err(MonarrError::Policy(
                "reservation rejected: release is blocklisted".into(),
            ));
        }
        Ok(())
    }

    async fn check_metadata_fetch_quota(
        &self,
        req: &monarr_racer::RacerPolicyCheckRequest,
    ) -> Result<()> {
        let rt = self.runtime()?;
        self.check_dispatch_allowed(req).await?;
        #[cfg(feature = "indexers")]
        if monarr_racer::normalize_tracker_key(&req.tracker_key) == "btn" {
            if let Some(budget) = rt.indexers.btn_quota_budget().await {
                if budget.remaining() == 0 {
                    return Err(MonarrError::Policy(
                        "dispatch held: BTN metadata fetch quota exhausted".into(),
                    ));
                }
            }
        }
        Ok(())
    }

    async fn resolve_route(
        &self,
        req: &monarr_racer::RacerPolicyCheckRequest,
    ) -> Result<(monarr_core::TransferBackendKind, String)> {
        let rt = self.runtime()?;
        self.check_dispatch_allowed(req).await?;
        #[cfg(any(
            feature = "bt-external",
            feature = "usenet",
            feature = "crossseed",
            feature = "guardian",
            feature = "media-library"
        ))]
        {
            let mut probe_req =
                if let Some(ih) = req.info_hash.as_deref().filter(|s| !s.trim().is_empty()) {
                    monarr_core::AddTransferRequest::from_source(
                        monarr_core::TransferSource::Magnet(format!("magnet:?xt=urn:btih:{ih}")),
                    )
                } else {
                    monarr_core::AddTransferRequest::from_source(
                        monarr_core::TransferSource::TorrentBytes(Vec::new()),
                    )
                };
            probe_req.preferred_backend = req.preferred_backend;
            probe_req.preferred_backend_name = req.backend_id.clone();
            probe_req.instance_id = req.backend_id.clone();
            probe_req.category = req.category.clone();
            probe_req.tracker_hint = Some(canonical_tracker_domain(&req.tracker_key));
            let backend = rt.transfers.probe_route(&probe_req).await?;
            return Ok((backend.kind(), backend.instance_id().to_string()));
        }
        #[cfg(not(any(
            feature = "bt-external",
            feature = "usenet",
            feature = "crossseed",
            feature = "guardian",
            feature = "media-library"
        )))]
        {
            let _ = req;
            Err(MonarrError::ModuleUnavailable(
                "TransferRouter not compiled".into(),
            ))
        }
    }

    async fn inspect_instance_transfers(
        &self,
        driver: monarr_core::TransferBackendKind,
        instance_id: &str,
    ) -> Result<Vec<monarr_core::TransferInfo>> {
        let rt = self.runtime()?;
        #[cfg(any(
            feature = "bt-external",
            feature = "usenet",
            feature = "crossseed",
            feature = "guardian",
            feature = "media-library"
        ))]
        {
            let Some(backend) = rt
                .transfers
                .backend_for_instance(instance_id)
                .await
                .filter(|b| b.kind() == driver)
            else {
                return Err(MonarrError::Policy(format!(
                    "transfer backend instance '{instance_id}' ({driver}) not registered"
                )));
            };
            backend.list_transfers().await
        }
        #[cfg(not(any(
            feature = "bt-external",
            feature = "usenet",
            feature = "crossseed",
            feature = "guardian",
            feature = "media-library"
        )))]
        {
            let _ = (driver, instance_id);
            Ok(Vec::new())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reader_validator_extracts_validated_lowercase_sha256_and_rejects_invalid_manifests() {
        let valid_hash = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let valid = serde_json::json!({
            "ok": true,
            "read_only": true,
            "offline": true,
            "source_sha256": valid_hash,
        });
        assert_eq!(extract_validated_source_sha256(&valid).unwrap(), valid_hash);

        let not_ok = serde_json::json!({
            "ok": false,
            "read_only": true,
            "offline": true,
            "source_sha256": valid_hash,
        });
        assert!(extract_validated_source_sha256(&not_ok).is_err());

        let missing_offline = serde_json::json!({
            "ok": true,
            "read_only": true,
            "source_sha256": valid_hash,
        });
        assert!(extract_validated_source_sha256(&missing_offline).is_err());

        let uppercase_hash = "0123456789ABCDEF0123456789abcdef0123456789abcdef0123456789abcdef";
        let uppercase = serde_json::json!({
            "ok": true,
            "read_only": true,
            "offline": true,
            "source_sha256": uppercase_hash,
        });
        assert!(extract_validated_source_sha256(&uppercase).is_err());

        let short = serde_json::json!({
            "ok": true,
            "read_only": true,
            "offline": true,
            "source_sha256": "0123456789abcdef",
        });
        assert!(extract_validated_source_sha256(&short).is_err());

        let non_hex = serde_json::json!({
            "ok": true,
            "read_only": true,
            "offline": true,
            "source_sha256": "zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz",
        });
        assert!(extract_validated_source_sha256(&non_hex).is_err());
    }

    #[test]
    fn reader_validator_refuses_with_sanitized_error_without_leaking_path() {
        let secret_path = std::path::Path::new("/nonexistent/secret-dir/book.epub");
        let err = validate_reader_source_with_child(secret_path).unwrap_err();
        let msg = err.to_string();
        assert!(!msg.contains("secret-dir"));
        assert!(!msg.contains("/nonexistent"));
        assert!(!msg.contains("book.epub"));
    }

    #[test]
    fn reader_proof_validator_accepts_valid_epub_and_cbz_and_ignores_extra_page_fields() {
        let src_sha = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let enc1 = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let rgba1 = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let enc2 = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
        let rgba2 = "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd";

        let epub_manifest = serde_json::json!({
            "ok": true,
            "read_only": true,
            "offline": true,
            "kind": "epub",
            "source_sha256": src_sha,
        });
        let epub_proof =
            extract_validated_reader_proof(std::path::Path::new("/tmp/Book.EPUB"), &epub_manifest)
                .unwrap();
        assert_eq!(epub_proof.source_sha256, src_sha);
        assert_eq!(epub_proof.pages, None);
        assert_eq!(epub_proof.comic_info, None);

        let cbz_manifest = serde_json::json!({
            "ok": true,
            "read_only": true,
            "offline": true,
            "kind": "cbz",
            "source_sha256": src_sha,
            "page_count": 2,
            "declared_page_count": 2,
            "pages": [
                {
                    "path": "001.png",
                    "format": "png",
                    "page_index": 1,
                    "width": 1000,
                    "height": 1400,
                    "encoded_bytes": 12345,
                    "decoded_rgba_bytes": 5600000,
                    "encoded_sha256": enc1,
                    "rgba_sha256": rgba1,
                },
                {
                    "path": "002.png",
                    "format": "png",
                    "page_index": 2,
                    "width": 1000,
                    "height": 1400,
                    "encoded_bytes": 12346,
                    "decoded_rgba_bytes": 5600000,
                    "encoded_sha256": enc2,
                    "rgba_sha256": rgba2,
                }
            ]
        });
        let cbz_proof =
            extract_validated_reader_proof(std::path::Path::new("/tmp/Issue.CBZ"), &cbz_manifest)
                .unwrap();
        assert_eq!(
            cbz_proof,
            monarr_core::ReaderValidationProof {
                source_sha256: src_sha.to_string(),
                pages: Some(vec![
                    monarr_core::VerifiedReaderPage {
                        page_index: 1,
                        width: 1000,
                        height: 1400,
                        encoded_sha256: enc1.to_string(),
                        rgba_sha256: rgba1.to_string(),
                    },
                    monarr_core::VerifiedReaderPage {
                        page_index: 2,
                        width: 1000,
                        height: 1400,
                        encoded_sha256: enc2.to_string(),
                        rgba_sha256: rgba2.to_string(),
                    },
                ]),
                comic_info: None,
            }
        );

        let mut with_comic_info = cbz_manifest.clone();
        with_comic_info.as_object_mut().unwrap().insert(
            "comic_info".to_string(),
            serde_json::json!({
                "series": "Saga",
                "number": "12",
                "volume": "2",
                "language_iso": "en",
            }),
        );
        let cbz_with_info = extract_validated_reader_proof(
            std::path::Path::new("/tmp/Issue.CBZ"),
            &with_comic_info,
        )
        .unwrap();
        assert_eq!(
            cbz_with_info.comic_info,
            Some(monarr_core::reader_proof::ComicInfoIdentity {
                series: Some("Saga".to_string()),
                number: Some("12".to_string()),
                volume: Some("2".to_string()),
                language_iso: Some("en".to_string()),
            })
        );

        let mut without_declared = cbz_manifest.clone();
        without_declared
            .as_object_mut()
            .unwrap()
            .remove("declared_page_count");
        assert!(extract_validated_reader_proof(
            std::path::Path::new("/tmp/issue.cbz"),
            &without_declared,
        )
        .is_ok());
    }

    #[test]
    fn reader_proof_validator_rejects_malformed_worker_proofs_and_redacts_paths() {
        let src_sha = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let enc1 = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let rgba1 = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let secret_cbz = std::path::Path::new("/secret-staging/private-comic.cbz");
        let secret_epub = std::path::Path::new("/secret-staging/private-book.epub");
        let secret_cbr = std::path::Path::new("/secret-staging/private-manga.cbr");

        let valid_page = serde_json::json!({
            "path": "001.png",
            "page_index": 1,
            "width": 800,
            "height": 1200,
            "encoded_sha256": enc1,
            "rgba_sha256": rgba1,
        });

        let assert_sanitized_err = |path: &std::path::Path, manifest: &serde_json::Value| {
            let err = extract_validated_reader_proof(path, manifest).unwrap_err();
            let msg = err.to_string();
            assert!(!msg.contains("secret-staging"));
            assert!(!msg.contains("private-comic"));
            assert!(!msg.contains("private-book"));
            assert!(!msg.contains("private-manga"));
        };

        // Kind mismatch & unsupported extension
        assert_sanitized_err(
            secret_cbz,
            &serde_json::json!({
                "ok": true, "read_only": true, "offline": true,
                "kind": "epub", "source_sha256": src_sha,
            }),
        );
        assert_sanitized_err(
            secret_epub,
            &serde_json::json!({
                "ok": true, "read_only": true, "offline": true,
                "kind": "cbz", "source_sha256": src_sha,
                "page_count": 1, "pages": [valid_page.clone()],
            }),
        );
        assert_sanitized_err(
            secret_cbr,
            &serde_json::json!({
                "ok": true, "read_only": true, "offline": true,
                "kind": "cbz", "source_sha256": src_sha,
                "page_count": 1, "pages": [valid_page.clone()],
            }),
        );

        // Missing/mismatched page_count, declared_page_count, or empty pages
        assert_sanitized_err(
            secret_cbz,
            &serde_json::json!({
                "ok": true, "read_only": true, "offline": true,
                "kind": "cbz", "source_sha256": src_sha,
                "page_count": 2, "pages": [valid_page.clone()],
            }),
        );
        assert_sanitized_err(
            secret_cbz,
            &serde_json::json!({
                "ok": true, "read_only": true, "offline": true,
                "kind": "cbz", "source_sha256": src_sha,
                "page_count": 1, "declared_page_count": 2, "pages": [valid_page.clone()],
            }),
        );
        assert_sanitized_err(
            secret_cbz,
            &serde_json::json!({
                "ok": true, "read_only": true, "offline": true,
                "kind": "cbz", "source_sha256": src_sha,
                "page_count": 1, "declared_page_count": null, "pages": [valid_page.clone()],
            }),
        );
        assert_sanitized_err(
            secret_cbz,
            &serde_json::json!({
                "ok": true, "read_only": true, "offline": true,
                "kind": "cbz", "source_sha256": src_sha,
                "page_count": 0, "pages": [],
            }),
        );

        // Malformed page entry: missing field, non-contiguous index, uppercase SHA
        assert_sanitized_err(
            secret_cbz,
            &serde_json::json!({
                "ok": true, "read_only": true, "offline": true,
                "kind": "cbz", "source_sha256": src_sha,
                "page_count": 1, "pages": [{
                    "page_index": 1, "width": 800, "height": 1200, "rgba_sha256": rgba1,
                }],
            }),
        );
        assert_sanitized_err(
            secret_cbz,
            &serde_json::json!({
                "ok": true, "read_only": true, "offline": true,
                "kind": "cbz", "source_sha256": src_sha,
                "page_count": 2, "pages": [
                    valid_page.clone(),
                    {
                        "page_index": 3, "width": 800, "height": 1200,
                        "encoded_sha256": enc1, "rgba_sha256": rgba1,
                    }
                ],
            }),
        );
        assert_sanitized_err(
            secret_cbz,
            &serde_json::json!({
                "ok": true, "read_only": true, "offline": true,
                "kind": "cbz", "source_sha256": src_sha,
                "page_count": 1, "pages": [{
                    "page_index": 1, "width": 800, "height": 1200,
                    "encoded_sha256": enc1.to_ascii_uppercase(), "rgba_sha256": rgba1,
                }],
            }),
        );
    }

    #[test]
    fn reader_proof_validator_rejects_invalid_comic_info_and_epub_metadata() {
        let src_sha = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let enc1 = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let rgba1 = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let secret_cbz = std::path::Path::new("/secret-staging/private-comic.cbz");
        let secret_epub = std::path::Path::new("/secret-staging/private-book.epub");
        let valid_page = serde_json::json!({
            "path": "001.png",
            "page_index": 1,
            "width": 800,
            "height": 1200,
            "encoded_sha256": enc1,
            "rgba_sha256": rgba1,
        });

        let assert_sanitized_err = |path: &std::path::Path, manifest: &serde_json::Value| {
            let err = extract_validated_reader_proof(path, manifest).unwrap_err();
            let msg = err.to_string();
            assert!(!msg.contains("secret-staging"));
            assert!(!msg.contains("private-comic"));
            assert!(!msg.contains("private-book"));
        };

        // EPUB must never carry comic_info metadata (even null).
        assert_sanitized_err(
            secret_epub,
            &serde_json::json!({
                "ok": true, "read_only": true, "offline": true,
                "kind": "epub", "source_sha256": src_sha,
                "comic_info": { "series": "Saga" },
            }),
        );
        assert_sanitized_err(
            secret_epub,
            &serde_json::json!({
                "ok": true, "read_only": true, "offline": true,
                "kind": "epub", "source_sha256": src_sha,
                "comic_info": serde_json::Value::Null,
            }),
        );

        // CBZ rejects non-object, null, empty, unknown/injected, and overlong comic_info fields.
        for bad_comic_info in [
            serde_json::json!("Saga"),
            serde_json::Value::Null,
            serde_json::json!({}),
            serde_json::json!({ "series": "Saga", "extra": "injected" }),
            serde_json::json!({ "series": "x".repeat(1024) }),
        ] {
            assert_sanitized_err(
                secret_cbz,
                &serde_json::json!({
                    "ok": true, "read_only": true, "offline": true,
                    "kind": "cbz", "source_sha256": src_sha,
                    "page_count": 1,
                    "pages": [valid_page.clone()],
                    "comic_info": bad_comic_info,
                }),
            );
        }
    }

    struct BootstrapTempDir(std::path::PathBuf);

    impl BootstrapTempDir {
        fn new(prefix: &str) -> Self {
            let p = std::env::temp_dir().join(format!("{prefix}-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&p).expect("create temp dir");
            Self(p)
        }
    }

    impl Drop for BootstrapTempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn bootstrap_test_config(dir: &std::path::Path) -> MonarrConfig {
        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = dir.to_path_buf();
        cfg.general.db_path = Some(dir.join("monarr.db"));
        cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
        cfg
    }

    async fn bootstrap_users(db: &Database, sql: &'static str) {
        db.with_conn(move |conn| {
            conn.execute_batch(sql)
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();
    }

    const INCOMPLETE_SETUP_USERS: &str =
        "INSERT INTO users (id, username, role, enabled, created_at, updated_at)
 VALUES ('r', 'reader', 'requester', 1, datetime('now'), datetime('now')),
        ('a', 'owner', 'admin', 0, datetime('now'), datetime('now'))";

    #[cfg(feature = "requests")]
    #[tokio::test]
    async fn native_bootstrap_survives_requesters_and_disabled_admins_until_handoff() {
        let tmp = BootstrapTempDir::new("monarr-native-setup");
        let db = Database::open_in_memory().unwrap();
        let mut cfg = bootstrap_test_config(&tmp.0);
        let file = ensure_first_boot_auth_token(&db, &tmp.0, &mut cfg)
            .await
            .unwrap()
            .unwrap();
        let token = cfg.web.auth_token.take().unwrap();
        bootstrap_users(&db, INCOMPLETE_SETUP_USERS).await;
        assert_eq!(
            ensure_first_boot_auth_token(&db, &tmp.0, &mut cfg)
                .await
                .unwrap()
                .as_ref(),
            Some(&file)
        );
        assert!(cfg
            .web
            .auth_token
            .take()
            .is_some_and(|t| t.expose_secret() == token.expose_secret()));

        // A role alone provides no credentials. A linked account is unusable
        // while the request portal cannot issue a Plex PIN.
        cfg.web.enable_requests_portal = false;
        for change in [
            "UPDATE users SET enabled=1 WHERE role='admin'",
            "UPDATE users SET plex_user_id=1234 WHERE role='admin'",
        ] {
            bootstrap_users(&db, change).await;
            assert_eq!(
                ensure_first_boot_auth_token(&db, &tmp.0, &mut cfg)
                    .await
                    .unwrap()
                    .as_ref(),
                Some(&file)
            );
            assert_eq!(
                cfg.web.auth_token.take().unwrap().expose_secret(),
                token.expose_secret()
            );
        }
        bootstrap_users(
            &db,
            "UPDATE users SET password_hash='example-hash', plex_user_id=NULL WHERE role='admin'",
        )
        .await;
        assert!(ensure_first_boot_auth_token(&db, &tmp.0, &mut cfg)
            .await
            .unwrap()
            .is_none());
        assert!(cfg.web.auth_token.is_none());

        bootstrap_users(&db, "DELETE FROM users").await;
        assert!(matches!(
            ensure_first_boot_auth_token(&db, &tmp.0, &mut cfg).await,
            Err(MonarrError::Config(_))
        ));
        assert!(cfg.web.auth_token.is_none());

        std::fs::remove_file(file).unwrap();
        assert!(ensure_first_boot_auth_token(&db, &tmp.0, &mut cfg)
            .await
            .unwrap()
            .is_some());
        assert!(cfg
            .web
            .auth_token
            .is_some_and(|t| t.expose_secret() != token.expose_secret()));
    }

    #[tokio::test]
    async fn native_bootstrap_with_users_requires_the_original_active_file() {
        for removed in [true, false] {
            let tmp = BootstrapTempDir::new("monarr-native-setup");
            let db = Database::open_in_memory().unwrap();
            let mut cfg = bootstrap_test_config(&tmp.0);
            let file = ensure_first_boot_auth_token(&db, &tmp.0, &mut cfg)
                .await
                .unwrap()
                .unwrap();
            let token = cfg.web.auth_token.take().unwrap();
            bootstrap_users(&db, INCOMPLETE_SETUP_USERS).await;

            if removed {
                std::fs::remove_file(&file).unwrap();
                assert!(ensure_first_boot_auth_token(&db, &tmp.0, &mut cfg)
                    .await
                    .unwrap()
                    .is_none());
                assert!(!file.exists());
            } else {
                std::fs::write(&file, "replacement").unwrap();
                assert!(matches!(
                    ensure_first_boot_auth_token(&db, &tmp.0, &mut cfg).await,
                    Err(MonarrError::Config(_))
                ));
            }
            assert!(cfg.web.auth_token.is_none());

            std::fs::write(&file, token.expose_secret()).unwrap();
            assert!(ensure_first_boot_auth_token(&db, &tmp.0, &mut cfg)
                .await
                .unwrap()
                .is_none());
            assert!(cfg.web.auth_token.is_none());
        }
    }

    #[tokio::test]
    async fn native_bootstrap_never_adopts_leftover_files_with_legacy_users() {
        let tmp = BootstrapTempDir::new("monarr-native-setup");
        let db = Database::open_in_memory().unwrap();
        let mut cfg = bootstrap_test_config(&tmp.0);
        bootstrap_users(&db, INCOMPLETE_SETUP_USERS).await;
        std::fs::write(tmp.0.join("bootstrap.token"), "legacy").unwrap();
        assert!(ensure_first_boot_auth_token(&db, &tmp.0, &mut cfg)
            .await
            .unwrap()
            .is_none());
        assert!(cfg.web.auth_token.is_none());
    }

    #[cfg(feature = "indexers")]
    #[tokio::test]
    async fn apply_native_indexer_rows_applies_valid_rows_and_skips_invalid_kind() {
        let tmp = BootstrapTempDir::new("monarr-apply-native-indexers");
        let mut cfg = bootstrap_test_config(&tmp.0);
        cfg.modules.web = false;
        let rt = MonarrRuntime::build(cfg)
            .await
            .expect("build runtime under indexers");

        assert_eq!(
            rt.load_native_indexers_from_db()
                .await
                .expect("load empty native indexers"),
            0
        );
        assert_eq!(rt.apply_native_indexer_rows(Vec::new()).await, 0);

        let now = chrono::Utc::now();
        let valid_row = monarr_db::NativeIndexerRow {
            id: "native-valid-torznab".to_string(),
            name: "Valid Torznab".to_string(),
            preset_id: None,
            kind: "torznab".to_string(),
            url: "https://example.invalid/torznab".to_string(),
            enabled: true,
            priority: 10,
            categories: vec![2000],
            requests_per_minute: 10,
            burst: 2,
            max_queries_per_hour: Some(100),
            interactive_reserve: Some(10),
            hunt_enabled: true,
            privacy: "private".to_string(),
            api_key_slot: None,
            api_user_slot: None,
            passkey_slot: None,
            cookie_slot: None,
            extra_params: std::collections::BTreeMap::new(),
            created_at: now,
            updated_at: now,
            seed_ratio: None,
            seed_time_mins: None,
            flaresolverr_enabled: false,
        };
        let invalid_row = monarr_db::NativeIndexerRow {
            id: "native-invalid-kind".to_string(),
            name: "Invalid Kind".to_string(),
            kind: "unsupported-kind".to_string(),
            ..valid_row.clone()
        };

        assert_eq!(
            rt.apply_native_indexer_rows(vec![valid_row, invalid_row])
                .await,
            1
        );

        rt.root_cancel.cancel();
        rt.core_cancel.cancel();
    }

    #[cfg(feature = "media-library")]
    #[tokio::test]
    async fn media_library_constructs_media_manager_independently() {
        let tmp = BootstrapTempDir::new("monarr-media-library");
        let rt = MonarrRuntime::build(bootstrap_test_config(&tmp.0))
            .await
            .expect("build runtime under media-library");
        let _ = &rt.media;
        #[cfg(not(feature = "media-tv"))]
        assert!(!rt.registry.is_enabled_sync(ModuleId::MediaTv));
        #[cfg(not(feature = "media-movies"))]
        assert!(!rt.registry.is_enabled_sync(ModuleId::MediaMovies));
        rt.root_cancel.cancel();
        rt.core_cancel.cancel();
    }

    #[cfg(any(feature = "media-books", feature = "media-illustrated"))]
    #[tokio::test]
    async fn reading_modules_register_default_off_and_respect_config_flags() {
        let tmp_default = BootstrapTempDir::new("monarr-reading-default");
        let rt_default = MonarrRuntime::build(bootstrap_test_config(&tmp_default.0))
            .await
            .expect("build default runtime");
        #[cfg(feature = "media-books")]
        assert!(!rt_default.registry.is_enabled_sync(ModuleId::MediaBooks));
        #[cfg(feature = "media-illustrated")]
        assert!(!rt_default
            .registry
            .is_enabled_sync(ModuleId::MediaIllustrated));
        rt_default.root_cancel.cancel();
        rt_default.core_cancel.cancel();

        let tmp_enabled = BootstrapTempDir::new("monarr-reading-enabled");
        let mut cfg = bootstrap_test_config(&tmp_enabled.0);
        #[cfg(feature = "media-books")]
        {
            cfg.modules.book_catalog = true;
        }
        #[cfg(feature = "media-illustrated")]
        {
            cfg.modules.illustrated_catalog = true;
        }
        let rt_enabled = MonarrRuntime::build(cfg)
            .await
            .expect("build enabled reading runtime");
        #[cfg(feature = "media-books")]
        assert!(rt_enabled.registry.is_enabled_sync(ModuleId::MediaBooks));
        #[cfg(feature = "media-illustrated")]
        assert!(rt_enabled
            .registry
            .is_enabled_sync(ModuleId::MediaIllustrated));
        rt_enabled.root_cancel.cancel();
        rt_enabled.core_cancel.cancel();
    }

    #[cfg(feature = "media-music")]
    #[tokio::test]
    async fn music_module_registers_default_off_and_respects_config_flag() {
        let tmp_default = BootstrapTempDir::new("monarr-music-default");
        let rt_default = MonarrRuntime::build(bootstrap_test_config(&tmp_default.0))
            .await
            .expect("build default runtime");
        assert!(!rt_default.registry.is_enabled_sync(ModuleId::MediaMusic));
        rt_default.root_cancel.cancel();
        rt_default.core_cancel.cancel();

        let tmp_enabled = BootstrapTempDir::new("monarr-music-enabled");
        let mut cfg = bootstrap_test_config(&tmp_enabled.0);
        cfg.modules.music_catalog = true;
        let rt_enabled = MonarrRuntime::build(cfg)
            .await
            .expect("build enabled music runtime");
        assert!(rt_enabled.registry.is_enabled_sync(ModuleId::MediaMusic));
        rt_enabled.root_cancel.cancel();
        rt_enabled.core_cancel.cancel();
    }

    #[cfg(all(unix, feature = "archive", feature = "media-library"))]
    #[tokio::test]
    async fn archive_watch_inbox_spawns_only_when_serving_and_configured() {
        let count_watch_tasks = |tasks: &[(&'static str, tokio::task::JoinHandle<()>)]| {
            tasks
                .iter()
                .filter(|(name, _)| *name == "archive_watch_inbox")
                .count()
        };

        let tmp_cli = BootstrapTempDir::new("monarr-archive-watch-cli");
        let mut cfg_cli = bootstrap_test_config(&tmp_cli.0);
        cfg_cli.modules.web = false;
        cfg_cli.media.archive_watch_dir = Some(tmp_cli.0.join("watch"));
        let rt_cli = MonarrRuntime::build(cfg_cli)
            .await
            .expect("build cli runtime");
        assert_eq!(count_watch_tasks(&rt_cli.core_tasks.lock().await), 0);
        rt_cli.root_cancel.cancel();
        rt_cli.core_cancel.cancel();

        let tmp_off = BootstrapTempDir::new("monarr-archive-watch-off");
        let mut cfg_off = bootstrap_test_config(&tmp_off.0);
        cfg_off.modules.web = false;
        cfg_off.media.archive_watch_dir = None;
        let rt_off = MonarrRuntime::build_for_serve(cfg_off)
            .await
            .expect("build serve runtime with archive_watch_dir disabled");
        assert_eq!(count_watch_tasks(&rt_off.core_tasks.lock().await), 0);
        rt_off.root_cancel.cancel();
        rt_off.core_cancel.cancel();

        let tmp_on = BootstrapTempDir::new("monarr-archive-watch-on");
        let mut cfg_on = bootstrap_test_config(&tmp_on.0);
        cfg_on.modules.web = false;
        cfg_on.media.archive_watch_dir = Some(tmp_on.0.join("watch"));
        let rt_on = MonarrRuntime::build_for_serve(cfg_on)
            .await
            .expect("build serve runtime with archive_watch_dir enabled");
        assert_eq!(count_watch_tasks(&rt_on.core_tasks.lock().await), 1);
        rt_on.root_cancel.cancel();
        rt_on.core_cancel.cancel();
    }

    #[cfg(feature = "mediaserver")]
    #[tokio::test]
    async fn mediaserver_constructs_with_shared_admission_controller() {
        let dir = std::env::temp_dir().join(format!("monarr-mediaserver-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = dir.clone();
        cfg.general.db_path = Some(dir.join("monarr.db"));
        cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
        cfg.modules.web = false;

        let rt = MonarrRuntime::build(cfg)
            .await
            .expect("build runtime under mediaserver");
        assert!(!rt.mediaserver.retention_stream_hold());
        rt.root_cancel.cancel();
        rt.core_cancel.cancel();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "mediaserver")]
    #[test]
    fn mediaserver_feed_roots_resolve_relative_default_and_reject_invalid_roots() {
        let cwd = std::env::current_dir().expect("current dir");

        let default_cfg = MonarrConfig::default();
        assert_eq!(
            collect_mediaserver_feed_roots(&default_cfg),
            vec![cwd.join("monarr-data/media/feeds")]
        );

        let mut cfg = MonarrConfig::default();
        let narrow_root = cwd.join("custom-feeds-root");
        let extra_root = cwd.join("extra-feeds-output");
        cfg.arr.feeds.root_path = narrow_root.clone();
        cfg.arr.feeds.allowed_output_roots = vec![
            std::path::PathBuf::from(""),
            std::path::PathBuf::from("."),
            std::path::PathBuf::from("./"),
            std::path::PathBuf::from(".."),
            std::path::PathBuf::from("/"),
            std::path::PathBuf::from("/tmp/../escape"),
            std::path::PathBuf::from("././nested-dot"),
            std::path::PathBuf::from("a/./b"),
            std::path::PathBuf::from("a/."),
            std::path::PathBuf::from("/tmp/./nested"),
            std::path::PathBuf::from(".//nested"),
            narrow_root.clone(),
            extra_root.clone(),
        ];

        assert_eq!(
            collect_mediaserver_feed_roots(&cfg),
            vec![narrow_root, extra_root]
        );
    }

    #[cfg(feature = "mediaserver")]
    #[tokio::test]
    async fn mediaserver_feed_access_policy_gates_on_feature_enable_revocation_and_reload() {
        let dir = std::env::temp_dir().join(format!(
            "monarr-mediaserver-feed-policy-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let narrow_root = dir.join("feeds");
        let extra_root = dir.join("feeds-extra");

        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = dir.clone();
        cfg.general.db_path = Some(dir.join("monarr.db"));
        cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
        cfg.modules.web = false;
        cfg.modules.media_feeds = true;
        cfg.arr.feeds.root_path = narrow_root.clone();
        cfg.arr.feeds.allowed_output_roots = vec![
            std::path::PathBuf::from("/"),
            std::path::PathBuf::from(".."),
            extra_root.clone(),
        ];

        let rt = MonarrRuntime::build(cfg)
            .await
            .expect("build runtime under mediaserver");
        let policy = build_mediaserver_feed_access_policy(&rt.config, &rt.registry);

        if cfg!(feature = "media-feeds") {
            assert_eq!(
                policy(),
                Some(vec![narrow_root.clone(), extra_root.clone()])
            );

            {
                let _reload_guard = rt.config.write().await;
                assert_eq!(policy(), None);
            }
            assert_eq!(
                policy(),
                Some(vec![narrow_root.clone(), extra_root.clone()])
            );

            rt.registry
                .set_enabled(ModuleId::MediaFeeds, false)
                .await
                .expect("disable MediaFeeds");
            assert_eq!(policy(), None);

            rt.registry
                .set_enabled(ModuleId::MediaFeeds, true)
                .await
                .expect("re-enable MediaFeeds");
            assert_eq!(policy(), Some(vec![narrow_root, extra_root]));
        } else {
            assert_eq!(policy(), None);
        }

        rt.root_cancel.cancel();
        rt.core_cancel.cancel();
        drop(rt);
        assert_eq!(policy(), None);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "mediaserver")]
    #[test]
    fn mediaserver_allowed_roots_include_configured_illustrated_roots_without_empty_paths() {
        let mut cfg = MonarrConfig::default();
        let media_root = std::path::PathBuf::from("/tmp/monarr-illustrated-media");
        let discovery_root = std::path::PathBuf::from("/tmp/monarr-illustrated-discovery");
        let book_root = std::path::PathBuf::from("/tmp/monarr-illustrated-books");
        cfg.storage.media_roots = vec![std::path::PathBuf::new(), media_root.clone()];
        cfg.media.discovery_roots = vec![discovery_root.clone(), media_root.clone()];
        cfg.media.book_root = book_root.clone();

        let roots = collect_mediaserver_allowed_roots(&cfg);
        assert!(roots.contains(&media_root));
        assert!(roots.contains(&discovery_root));
        assert!(roots.contains(&book_root));
        assert!(roots.iter().all(|p| !p.as_os_str().is_empty()));
    }

    #[cfg(all(
        unix,
        feature = "reader-check",
        feature = "media-illustrated",
        feature = "mediaserver"
    ))]
    #[tokio::test]
    async fn mediaserver_reader_pages_access_policy_gates_on_registry_and_shared_cfg() {
        let tmp = BootstrapTempDir::new("monarr-mediaserver-reader-policy");
        let mut cfg = bootstrap_test_config(&tmp.0);
        cfg.modules.web = false;
        cfg.modules.illustrated_catalog = true;
        cfg.modules.mediaserver = true;

        let rt = MonarrRuntime::build(cfg)
            .await
            .expect("build runtime under mediaserver + media-illustrated");
        let policy = build_mediaserver_reader_pages_access_policy(&rt.config, &rt.registry);

        assert!(policy());

        {
            let _reload_guard = rt.config.write().await;
            assert!(!policy());
        }
        assert!(policy());

        rt.registry
            .set_enabled(ModuleId::MediaIllustrated, false)
            .await
            .expect("disable MediaIllustrated");
        assert!(!policy());

        rt.registry
            .set_enabled(ModuleId::MediaIllustrated, true)
            .await
            .expect("re-enable MediaIllustrated");
        assert!(policy());

        rt.registry
            .set_enabled(ModuleId::MediaServer, false)
            .await
            .expect("disable MediaServer");
        assert!(!policy());

        rt.registry
            .set_enabled(ModuleId::MediaServer, true)
            .await
            .expect("re-enable MediaServer");
        assert!(policy());

        rt.config.write().await.modules.illustrated_catalog = false;
        assert!(!policy());
        rt.config.write().await.modules.illustrated_catalog = true;
        assert!(policy());

        rt.config.write().await.modules.mediaserver = false;
        assert!(!policy());
        rt.config.write().await.modules.mediaserver = true;
        assert!(policy());

        rt.root_cancel.cancel();
        rt.core_cancel.cancel();
        drop(rt);
        assert!(!policy());
    }

    #[tokio::test]
    async fn inspection_registers_enabled_modules_without_starting_workers() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = dir.path().to_path_buf();
        cfg.general.db_path = Some(dir.path().join("monarr.db"));
        cfg.modules.web = false;
        cfg.modules.indexers = true;
        cfg.globe.auto_detect_wan_home = true;
        cfg.globe.home_lat = None;
        cfg.globe.home_lon = None;
        let rt = MonarrRuntime::build_for_inspection(cfg).await.unwrap();
        assert!(rt.core_tasks.lock().await.is_empty());
        #[cfg(feature = "indexers")]
        assert!(rt.registry.is_enabled_sync(ModuleId::Indexers));
    }

    #[tokio::test]
    async fn build_for_local_secrets_spawns_no_background_tasks_and_supports_vault_ops() {
        let dir =
            std::env::temp_dir().join(format!("monarr-local-secrets-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = dir.clone();
        cfg.general.db_path = Some(dir.join("monarr.db"));
        cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
        cfg.globe.auto_detect_wan_home = true;
        cfg.globe.home_lat = None;
        cfg.globe.home_lon = None;
        cfg.modules.web = false;
        cfg.modules.indexers = true;
        cfg.modules.bt_external = true;

        let rt = MonarrRuntime::build_for_local_secrets(cfg)
            .await
            .expect("build local secrets runtime");
        assert!(rt.core_tasks.lock().await.is_empty());
        assert!(rt.vault_persistent);
        assert!(!rt.registry.is_enabled_sync(ModuleId::Indexers));
        assert!(!rt.registry.is_enabled_sync(ModuleId::BtExternal));

        let set_res = rt
            .secrets_set(
                "btn.api_key",
                serde_json::json!({
                    "value": "local-secrets-test-key-1234",
                    "verify": false,
                }),
            )
            .await
            .expect("set secret in local secrets mode");
        assert_eq!(set_res["status"], "stored");
        assert_eq!(set_res["key"], "btn.api_key");

        let list_res = rt
            .secrets_list()
            .await
            .expect("list secrets in local secrets mode");
        assert!(list_res["secrets"].as_array().is_some_and(|arr| {
            arr.iter()
                .any(|s| s["key"] == "btn.api_key" && s["configured"] == true)
        }));

        let del_res = rt
            .secrets_delete("btn.api_key")
            .await
            .expect("delete secret in local secrets mode");
        assert_eq!(del_res["deleted"], true);

        rt.root_cancel.cancel();
        rt.core_cancel.cancel();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn resolve_config_vault_placeholders_resolves_valid_and_clears_missing_invalid_reserved_nntp_without_fallback(
    ) {
        let dir =
            std::env::temp_dir().join(format!("monarr-nntp-resolve-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let db = Database::open(&dir.join("monarr.db")).expect("open db");
        let (vault, _) = init_persistent_vault(&dir, None, None).expect("init vault");

        for (key, val) in [
            ("usenet.custom-valid.password", "VALID-CUSTOM-PW"),
            ("usenet.news.example.password", "IMPLICIT-HOST-PW"),
        ] {
            let (ct, nonce) = vault.seal(key, val).expect("seal");
            db.upsert_vault_secret(key, &ct, &nonce, "NNTP", "VALI...PW")
                .await
                .expect("upsert");
        }

        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = dir.clone();
        cfg.usenet.servers = vec![
            monarr_core::config::NntpServerConfig {
                name: "ValidExplicit".into(),
                host: "news.example".into(),
                port: 563,
                use_tls: true,
                username: Some("u1".into()),
                password: Some(SecretString::new("${secret:usenet.custom-valid.password}")),
                connections: 4,
                priority: 0,
            },
            monarr_core::config::NntpServerConfig {
                name: "MissingExplicit".into(),
                host: "news.example".into(),
                port: 563,
                use_tls: true,
                username: Some("u2".into()),
                password: Some(SecretString::new("${secret:usenet.missing-slot.password}")),
                connections: 4,
                priority: 1,
            },
            monarr_core::config::NntpServerConfig {
                name: "InvalidExplicit".into(),
                host: "news.example".into(),
                port: 563,
                use_tls: true,
                username: Some("u3".into()),
                password: Some(SecretString::new("${secret:bad:key}")),
                connections: 4,
                priority: 2,
            },
            monarr_core::config::NntpServerConfig {
                name: "ReservedExplicit".into(),
                host: "news.example".into(),
                port: 563,
                use_tls: true,
                username: Some("u4".into()),
                password: Some(SecretString::new(
                    "${secret:usenet.archive.0123456789abcdef0123456789abcdef01234567}",
                )),
                connections: 4,
                priority: 3,
            },
            monarr_core::config::NntpServerConfig {
                name: "Redacted".into(),
                host: "news.example".into(),
                port: 563,
                use_tls: true,
                username: Some("u5".into()),
                password: Some(SecretString::new("[REDACTED]")),
                connections: 4,
                priority: 4,
            },
        ];

        resolve_config_vault_placeholders(&db, &vault, &mut cfg).await;

        assert_eq!(
            cfg.usenet.servers[0]
                .password
                .as_ref()
                .map(|s| s.expose_secret()),
            Some("VALID-CUSTOM-PW")
        );
        assert_eq!(
            cfg.usenet.servers[1]
                .password
                .as_ref()
                .map(|s| s.expose_secret()),
            Some("")
        );
        assert_eq!(
            cfg.usenet.servers[2]
                .password
                .as_ref()
                .map(|s| s.expose_secret()),
            Some("")
        );
        assert_eq!(
            cfg.usenet.servers[3]
                .password
                .as_ref()
                .map(|s| s.expose_secret()),
            Some("")
        );
        assert_eq!(
            cfg.usenet.servers[4]
                .password
                .as_ref()
                .map(|s| s.expose_secret()),
            Some("[REDACTED]")
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn resolve_config_vault_placeholders_skips_retired_arr_sync_sources() {
        let dir =
            std::env::temp_dir().join(format!("monarr-arr-sync-resolve-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let db = Database::open(&dir.join("monarr.db")).expect("open db");
        let (vault, _) = init_persistent_vault(&dir, None, None).expect("init vault");

        for (key, val) in [
            ("arr_sync.sonarr.api_key", "RETIRED-SONARR-SECRET"),
            ("arr_sync.radarr.api_key", "RETIRED-RADARR-SECRET"),
            ("arr_sync.prowlarr.api_key", "RETIRED-PROWLARR-SECRET"),
            ("arr_sync.lidarr.api_key", "ACTIVE-LIDARR-SECRET"),
        ] {
            let (ct, nonce) = vault.seal(key, val).expect("seal");
            db.upsert_vault_secret(key, &ct, &nonce, "ArrSync", "RETI...RET")
                .await
                .expect("upsert");
        }

        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = dir.clone();
        cfg.arr_sync = vec![
            monarr_core::config::ArrSourceConfig {
                id: "sonarr".into(),
                name: "Sonarr".into(),
                kind: ArrAppKind::Sonarr,
                url: "http://127.0.0.1:8989".into(),
                api_key: SecretString::new("${secret:arr_sync.sonarr.api_key}"),
                enabled: true,
                sync_indexers: true,
                sync_library: true,
            },
            monarr_core::config::ArrSourceConfig {
                id: "radarr".into(),
                name: "Radarr".into(),
                kind: ArrAppKind::Radarr,
                url: "http://127.0.0.1:7878".into(),
                api_key: SecretString::new("${secret:arr_sync.radarr.api_key}"),
                enabled: true,
                sync_indexers: true,
                sync_library: true,
            },
            monarr_core::config::ArrSourceConfig {
                id: "prowlarr".into(),
                name: "Prowlarr".into(),
                kind: ArrAppKind::Prowlarr,
                url: "http://127.0.0.1:9696".into(),
                api_key: SecretString::new("${secret:arr_sync.prowlarr.api_key}"),
                enabled: true,
                sync_indexers: true,
                sync_library: true,
            },
            monarr_core::config::ArrSourceConfig {
                id: "lidarr".into(),
                name: "Lidarr".into(),
                kind: ArrAppKind::Lidarr,
                url: "http://127.0.0.1:8686".into(),
                api_key: SecretString::new("${secret:arr_sync.lidarr.api_key}"),
                enabled: true,
                sync_indexers: false,
                sync_library: true,
            },
        ];

        resolve_config_vault_placeholders(&db, &vault, &mut cfg).await;

        assert_eq!(
            cfg.arr_sync[0].api_key.expose_secret(),
            "${secret:arr_sync.sonarr.api_key}"
        );
        assert_eq!(
            cfg.arr_sync[1].api_key.expose_secret(),
            "${secret:arr_sync.radarr.api_key}"
        );
        assert_eq!(
            cfg.arr_sync[2].api_key.expose_secret(),
            "${secret:arr_sync.prowlarr.api_key}"
        );
        assert_eq!(
            cfg.arr_sync[3].api_key.expose_secret(),
            "ACTIVE-LIDARR-SECRET"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn retired_prowlarr_arr_sync_sends_zero_network_traffic_on_startup_and_sync() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind sink");
        let addr = listener.local_addr().expect("sink addr");
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = Arc::clone(&hits);
        let srv = tokio::spawn(async move {
            while let Ok((_sock, _)) = listener.accept().await {
                hits_srv.fetch_add(1, Ordering::SeqCst);
            }
        });

        let tmp = BootstrapTempDir::new("monarr-prowlarr-arr-sync-retired");
        let mut cfg = bootstrap_test_config(&tmp.0);
        cfg.modules.web = false;
        cfg.modules.indexers = true;
        cfg.modules.media_tv = true;
        cfg.modules.media_movies = true;
        cfg.arr_sync = vec![monarr_core::config::ArrSourceConfig {
            id: "prowlarr-legacy".into(),
            name: "Legacy Prowlarr".into(),
            kind: ArrAppKind::Prowlarr,
            url: format!("http://{addr}"),
            api_key: SecretString::new("${secret:custom.prowlarr.slot}"),
            enabled: true,
            sync_indexers: true,
            sync_library: true,
        }];

        let rt = MonarrRuntime::build(cfg).await.expect("build runtime");
        assert_eq!(
            rt.config.read().await.arr_sync[0].api_key.expose_secret(),
            "${secret:custom.prowlarr.slot}"
        );

        #[cfg(feature = "indexers")]
        {
            let rep = rt.indexers.sync_from_arr().await.expect("sync_from_arr");
            assert_eq!(rep.synced_count, 0);
            assert!(rep.sources.is_empty());
        }

        #[cfg(feature = "media-library")]
        {
            let rep = rt
                .media
                .discover_and_catalog(monarr_media::DiscoverLibraryRequest {
                    roots: None,
                    sync_arr: Some(true),
                    dry_run: Some(true),
                    ..Default::default()
                })
                .await
                .expect("discover_and_catalog");
            assert!(rep.arr_sources.is_empty());
        }

        rt.root_cancel.cancel();
        rt.core_cancel.cancel();
        srv.abort();
        assert_eq!(
            hits.load(Ordering::SeqCst),
            0,
            "retired Prowlarr arr_sync must cause zero outbound connections"
        );
    }
}

#[cfg(all(
    test,
    feature = "racer",
    feature = "indexers",
    feature = "bt-external",
    feature = "media-movies",
    feature = "media-tv"
))]
mod w06_tests {
    use super::*;
    use chrono::Utc;
    use monarr_core::{
        config::{
            ExternalClientsConfig, IndexerConfig, IndexerKind, QbittorrentConfig,
            TransmissionConfig,
        },
        CatalogItem, MonarrEvent, ReleaseCandidate, TransferBackend, TransferBackendKind,
        TransferBinding, TransferBindingState, TransferInfo, TransferState,
    };
    use monarr_db::{Database, RacerFilterRow};
    use monarr_racer::{AutobrrFilterConfig, BtnAnnounceMetadata, IrcAnnounce, RacerActionUpsert};
    use std::collections::HashMap;
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Mutex;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    type MockHttpResp = (u16, Vec<(String, String)>, Vec<u8>);

    fn query_param(path_and_query: &str, key: &str) -> Option<String> {
        let query = path_and_query.split_once('?')?.1;
        for pair in query.split('&') {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            if k == key {
                return Some(v.to_string());
            }
        }
        None
    }

    async fn read_http_request(
        stream: &mut tokio::net::TcpStream,
    ) -> Option<(String, String, HashMap<String, String>, Vec<u8>)> {
        let mut buf = Vec::with_capacity(4096);
        let mut tmp = [0u8; 4096];
        let hdr_end = loop {
            let n = stream.read(&mut tmp).await.ok()?;
            if n == 0 {
                return None;
            }
            buf.extend_from_slice(&tmp[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos;
            }
        };
        let hdr_str = String::from_utf8_lossy(&buf[..hdr_end]);
        let mut lines = hdr_str.split("\r\n");
        let req_line = lines.next()?;
        let mut req_parts = req_line.split_whitespace();
        let method = req_parts.next()?.to_string();
        let target = req_parts.next()?.to_string();
        let mut headers = HashMap::new();
        let mut content_len = 0usize;
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                let kl = k.trim().to_ascii_lowercase();
                let val = v.trim().to_string();
                if kl == "content-length" {
                    content_len = val.parse().unwrap_or(0);
                }
                headers.insert(kl, val);
            }
        }
        let body_start = hdr_end + 4;
        while buf.len() < body_start + content_len {
            let n = stream.read(&mut tmp).await.ok()?;
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
        }
        let end = (body_start + content_len).min(buf.len());
        Some((method, target, headers, buf[body_start..end].to_vec()))
    }

    async fn spawn_http_mock<F>(handler: F) -> String
    where
        F: Fn(
                String,
                String,
                HashMap<String, String>,
                Vec<u8>,
            ) -> Pin<Box<dyn Future<Output = MockHttpResp> + Send>>
            + Send
            + Sync
            + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind w06 mock http");
        let addr = listener.local_addr().unwrap();
        let handler = Arc::new(handler);
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let h = Arc::clone(&handler);
                tokio::spawn(async move {
                    if let Some((method, target, headers, body)) =
                        read_http_request(&mut stream).await
                    {
                        let (status, extra_headers, resp_body) =
                            h(method, target, headers, body).await;
                        let reason = match status {
                            200 => "OK",
                            404 => "Not Found",
                            409 => "Conflict",
                            502 => "Bad Gateway",
                            _ => "Status",
                        };
                        let mut head = format!(
                            "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n",
                            resp_body.len()
                        );
                        for (k, v) in extra_headers {
                            head.push_str(&format!("{k}: {v}\r\n"));
                        }
                        head.push_str("\r\n");
                        let _ = stream.write_all(head.as_bytes()).await;
                        let _ = stream.write_all(&resp_body).await;
                        let _ = stream.shutdown().await;
                    }
                });
            }
        });
        format!("http://{addr}")
    }

    struct RuntimeTempDir(std::path::PathBuf);

    impl RuntimeTempDir {
        fn new(prefix: &str) -> Self {
            let p = std::env::temp_dir().join(format!("{prefix}-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&p).expect("create runtime w06 tempdir");
            Self(p)
        }
    }

    impl Drop for RuntimeTempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn test_runtime_cfg(root: &std::path::Path) -> MonarrConfig {
        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = root.to_path_buf();
        cfg.general.db_path = Some(root.join("monarr.db"));
        cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
        cfg.modules.web = false;
        cfg
    }

    fn build_test_torrent(name: &str, seed_byte: u8) -> (Vec<u8>, String) {
        let mut info = Vec::new();
        info.extend_from_slice(b"d6:lengthi1024e4:name");
        info.extend_from_slice(format!("{}:{name}", name.len()).as_bytes());
        info.extend_from_slice(b"12:piece lengthi16384e6:pieces20:");
        info.extend_from_slice(&[seed_byte; 20]);
        info.push(b'e');

        let digest = ring::digest::digest(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY, &info);
        let hash = hex::encode(digest.as_ref());

        let announce = b"http://127.0.0.1/announce";
        let mut full = Vec::new();
        full.extend_from_slice(b"d8:announce");
        full.extend_from_slice(format!("{}:", announce.len()).as_bytes());
        full.extend_from_slice(announce);
        full.extend_from_slice(b"4:info");
        full.extend_from_slice(&info);
        full.push(b'e');
        (full, hash)
    }

    fn parse_multipart_qbit_add(
        headers: &HashMap<String, String>,
        body: &[u8],
    ) -> (String, String, Vec<String>, bool) {
        let ctype = headers
            .get("content-type")
            .map(String::as_str)
            .unwrap_or("");
        let boundary = ctype
            .split("boundary=")
            .nth(1)
            .map(|s| s.split(';').next().unwrap_or("").trim().trim_matches('"'))
            .unwrap_or("");
        let mut info_hash = String::new();
        let mut name = "MockRelease".to_string();
        let mut tags = Vec::new();
        let mut paused = false;
        if boundary.is_empty() {
            return (info_hash, name, tags, paused);
        }
        let delim = format!("--{boundary}").into_bytes();
        let mut pos = 0usize;
        while let Some(rel) = body[pos..]
            .windows(delim.len())
            .position(|w| w == delim.as_slice())
        {
            let part_start = pos + rel + delim.len();
            if body[part_start..].starts_with(b"--") {
                break;
            }
            let after_delim = if body[part_start..].starts_with(b"\r\n") {
                part_start + 2
            } else {
                part_start
            };
            let Some(next_rel) = body[after_delim..]
                .windows(delim.len())
                .position(|w| w == delim.as_slice())
            else {
                break;
            };
            let mut part = &body[after_delim..after_delim + next_rel];
            if part.ends_with(b"\r\n") {
                part = &part[..part.len() - 2];
            }
            if let Some(hdr_end) = part.windows(4).position(|w| w == b"\r\n\r\n") {
                let hdrs = String::from_utf8_lossy(&part[..hdr_end]);
                let val = &part[hdr_end + 4..];
                if hdrs.contains("name=\"torrents\"") {
                    if let Some(ipos) = val.windows(7).position(|w| w == b"4:infod") {
                        if val.len() > ipos + 7 {
                            let info_slice = &val[ipos + 6..val.len() - 1];
                            let d = ring::digest::digest(
                                &ring::digest::SHA1_FOR_LEGACY_USE_ONLY,
                                info_slice,
                            );
                            info_hash = hex::encode(d.as_ref());
                        }
                    }
                } else if hdrs.contains("name=\"urls\"") {
                    let s = String::from_utf8_lossy(val);
                    if let Some(btih) = s.to_ascii_lowercase().split("urn:btih:").nth(1) {
                        info_hash = btih
                            .chars()
                            .take_while(|c| c.is_ascii_hexdigit())
                            .collect::<String>();
                    }
                    name = s.trim().to_string();
                } else if hdrs.contains("name=\"tags\"") {
                    tags = String::from_utf8_lossy(val)
                        .split(',')
                        .map(|t| t.trim().to_string())
                        .filter(|t| !t.is_empty())
                        .collect();
                } else if (hdrs.contains("name=\"paused\"") || hdrs.contains("name=\"stopped\""))
                    && String::from_utf8_lossy(val)
                        .trim()
                        .eq_ignore_ascii_case("true")
                {
                    paused = true;
                }
            }
            pos = after_delim + next_rel;
        }
        (info_hash, name, tags, paused)
    }

    #[derive(Clone)]
    struct QbitMockRow {
        hash: String,
        name: String,
        tags: Vec<String>,
        paused: bool,
        save_path: String,
    }

    struct QbitMockState {
        torrents: Mutex<HashMap<String, QbitMockRow>>,
        add_requests: AtomicUsize,
        add_accepts: AtomicUsize,
        delete_requests: AtomicUsize,
        drop_next_add_reply: AtomicBool,
        deliver_when_dropping: AtomicBool,
        fail_next_info: AtomicBool,
        default_save_path: String,
    }

    async fn spawn_qbit_mock(save_path: String) -> (String, Arc<QbitMockState>) {
        let state = Arc::new(QbitMockState {
            torrents: Mutex::new(HashMap::new()),
            add_requests: AtomicUsize::new(0),
            add_accepts: AtomicUsize::new(0),
            delete_requests: AtomicUsize::new(0),
            drop_next_add_reply: AtomicBool::new(false),
            deliver_when_dropping: AtomicBool::new(false),
            fail_next_info: AtomicBool::new(false),
            default_save_path: save_path,
        });
        let st_srv = Arc::clone(&state);
        let url = spawn_http_mock(move |_method, target, headers, body| {
            let st = Arc::clone(&st_srv);
            Box::pin(async move {
                let path = target.split('?').next().unwrap_or(target.as_str());
                match path {
                    "/api/v2/auth/login" => (
                        200,
                        vec![("Set-Cookie".into(), "SID=w06sid; Path=/".into())],
                        b"Ok.".to_vec(),
                    ),
                    "/api/v2/app/version" => (200, vec![], b"v5.1.0".to_vec()),
                    "/api/v2/app/webapiVersion" => (200, vec![], b"2.11.4".to_vec()),
                    "/api/v2/app/buildInfo" => (
                        200,
                        vec![("Content-Type".into(), "application/json".into())],
                        serde_json::to_vec(&serde_json::json!({"libtorrent": "2.0.10"})).unwrap(),
                    ),
                    "/api/v2/torrents/add" => {
                        st.add_requests.fetch_add(1, Ordering::SeqCst);
                        let (hash, name, tags, paused) = parse_multipart_qbit_add(&headers, &body);
                        let drop_reply = st.drop_next_add_reply.swap(false, Ordering::SeqCst);
                        let deliver = st.deliver_when_dropping.load(Ordering::SeqCst);
                        if drop_reply {
                            if deliver && !hash.is_empty() {
                                st.torrents.lock().unwrap().insert(
                                    hash.clone(),
                                    QbitMockRow {
                                        hash,
                                        name,
                                        tags,
                                        paused,
                                        save_path: st.default_save_path.clone(),
                                    },
                                );
                            }
                            st.fail_next_info.store(true, Ordering::SeqCst);
                            return (502, vec![], b"reply lost".to_vec());
                        }
                        if !hash.is_empty() {
                            st.add_accepts.fetch_add(1, Ordering::SeqCst);
                            st.torrents.lock().unwrap().insert(
                                hash.clone(),
                                QbitMockRow {
                                    hash,
                                    name,
                                    tags,
                                    paused,
                                    save_path: st.default_save_path.clone(),
                                },
                            );
                        }
                        (200, vec![], b"Ok.".to_vec())
                    }
                    "/api/v2/torrents/info" => {
                        if st.fail_next_info.swap(false, Ordering::SeqCst) {
                            return (502, vec![], b"inventory unavailable".to_vec());
                        }
                        let filter_hash =
                            query_param(&target, "hashes").map(|h| h.to_ascii_lowercase());
                        let guard = st.torrents.lock().unwrap();
                        let rows: Vec<Value> = guard
                            .values()
                            .filter(|r| {
                                filter_hash
                                    .as_deref()
                                    .is_none_or(|f| f == r.hash.to_ascii_lowercase())
                            })
                            .map(|r| {
                                serde_json::json!({
                                    "hash": r.hash,
                                    "name": r.name,
                                    "save_path": r.save_path,
                                    "content_path": format!("{}/{}", r.save_path, r.name),
                                    "state": if r.paused { "pausedDL" } else { "downloading" },
                                    "progress": 0.1,
                                    "size": 1024,
                                    "added_on": 100,
                                    "completion_on": 0,
                                    "tags": r.tags.join(", "),
                                    "category": "movies",
                                    "tracker": ""
                                })
                            })
                            .collect();
                        (
                            200,
                            vec![("Content-Type".into(), "application/json".into())],
                            serde_json::to_vec(&rows).unwrap(),
                        )
                    }
                    "/api/v2/sync/maindata" => {
                        if st.fail_next_info.swap(false, Ordering::SeqCst) {
                            return (502, vec![], b"inventory unavailable".to_vec());
                        }
                        let guard = st.torrents.lock().unwrap();
                        let mut map = serde_json::Map::new();
                        for r in guard.values() {
                            map.insert(
                                r.hash.clone(),
                                serde_json::json!({
                                    "name": r.name,
                                    "save_path": r.save_path,
                                    "content_path": format!("{}/{}", r.save_path, r.name),
                                    "state": if r.paused { "pausedDL" } else { "downloading" },
                                    "progress": 0.1,
                                    "size": 1024,
                                    "added_on": 100,
                                    "completion_on": 0,
                                    "tags": r.tags.join(", "),
                                    "category": "movies",
                                }),
                            );
                        }
                        let payload = serde_json::json!({
                            "rid": 1,
                            "full_update": true,
                            "torrents": map,
                            "server_state": {
                                "free_space_on_disk": 100_000_000_000_u64,
                                "connection_status": "connected"
                            }
                        });
                        (
                            200,
                            vec![("Content-Type".into(), "application/json".into())],
                            serde_json::to_vec(&payload).unwrap(),
                        )
                    }
                    "/api/v2/torrents/delete" => {
                        st.delete_requests.fetch_add(1, Ordering::SeqCst);
                        (200, vec![], b"Ok.".to_vec())
                    }
                    "/api/v2/torrents/files" | "/api/v2/torrents/trackers" => (
                        200,
                        vec![("Content-Type".into(), "application/json".into())],
                        b"[]".to_vec(),
                    ),
                    "/api/v2/torrents/properties" => (
                        200,
                        vec![("Content-Type".into(), "application/json".into())],
                        b"{\"is_private\":false}".to_vec(),
                    ),
                    _ => (404, vec![], b"not found".to_vec()),
                }
            })
        })
        .await;
        (url, state)
    }

    async fn wait_for_racer_action(
        rx: &mut tokio::sync::broadcast::Receiver<MonarrEvent>,
        expected_title: &str,
    ) -> (String, Option<String>) {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            match tokio::time::timeout_at(deadline, rx.recv()).await {
                Ok(Ok(MonarrEvent::RacerActionExecuted {
                    title,
                    status,
                    detail,
                    ..
                })) if title == expected_title => return (status, detail),
                Ok(Ok(_)) | Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => {}
                Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => {
                    panic!("event bus closed waiting for {expected_title}");
                }
                Err(_) => panic!("timed out waiting for RacerActionExecuted for {expected_title}"),
            }
        }
    }

    #[tokio::test]
    async fn w06_runtime_reopen_after_shutdown_leaves_db_unlocked_for_normal_and_local_secrets(
    ) -> Result<()> {
        let tmp = RuntimeTempDir::new("monarr-w06-reopen");
        let cfg_ls = test_runtime_cfg(&tmp.0);
        let db_path = cfg_ls.resolved_db_path();

        let rt_ls = MonarrRuntime::build_for_local_secrets(cfg_ls).await?;
        rt_ls.shutdown(std::time::Duration::from_secs(5)).await;
        drop(rt_ls);

        let mut cfg = test_runtime_cfg(&tmp.0);
        cfg.modules.racer = true;
        cfg.modules.indexers = true;
        let rt = MonarrRuntime::build(cfg).await?;
        rt.registry.start_enabled().await;
        rt.shutdown(std::time::Duration::from_secs(5)).await;
        drop(rt);

        let db = Database::open(&db_path)?;
        assert!(db.pending_torrent_attempts().await?.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn w06_runtime_races_irc_rss_manual_retry_blocklist_double_restart_and_mirror(
    ) -> Result<()> {
        let tmp = RuntimeTempDir::new("monarr-w06-runtime-race");
        let dl_root = tmp.0.join("downloads");
        let movie_root = tmp.0.join("movies");
        std::fs::create_dir_all(&dl_root)?;
        std::fs::create_dir_all(&movie_root)?;

        let (qb_prim_url, qb_prim) = spawn_qbit_mock(dl_root.to_string_lossy().to_string()).await;
        let (qb_mir_url, qb_mir) = spawn_qbit_mock(dl_root.to_string_lossy().to_string()).await;

        let (tor_race, hash_race) = build_test_torrent("W06.Runtime.Film.2026.1080p.WEB-DL", 0x31);
        let (tor_wait, hash_wait) = build_test_torrent("W06.Delayed.Block.2026.1080p.WEB-DL", 0x32);
        let (tor_drop, hash_drop) = build_test_torrent("W06.DropReply.2026.1080p.WEB-DL", 0x33);
        let (tor_unb, hash_unbound) =
            build_test_torrent("W06.Unbound.Blocked.2026.1080p.WEB-DL", 0x34);
        let mirror_hash = "9a".repeat(20);

        struct IdxMockState {
            rss_xml: Mutex<String>,
            torrents: HashMap<String, Vec<u8>>,
            delay_9001_ms: u64,
        }
        let mut tor_map = HashMap::new();
        tor_map.insert("9001".to_string(), tor_race.clone());
        tor_map.insert("9002".to_string(), tor_wait.clone());
        tor_map.insert("9003".to_string(), tor_drop.clone());
        tor_map.insert("9004".to_string(), tor_unb.clone());

        let pub_date = (Utc::now() - chrono::Duration::hours(1)).to_rfc2822();
        let initial_rss = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
  <channel>
    <item>
      <title>W06.Runtime.Film.2026.1080p.WEB-DL</title>
      <guid>rss-w06-9001</guid>
      <pubDate>{pub_date}</pubDate>
      <link>magnet:?xt=urn:btih:{hash_race}</link>
      <enclosure url="magnet:?xt=urn:btih:{hash_race}" length="4000000000" type="application/x-bittorrent" />
      <torznab:attr name="infohash" value="{hash_race}" />
      <torznab:attr name="seeders" value="25" />
      <torznab:attr name="tmdbid" value="9990601" />
    </item>
  </channel>
</rss>"#
        );
        let idx_state = Arc::new(IdxMockState {
            rss_xml: Mutex::new(initial_rss),
            torrents: tor_map,
            delay_9001_ms: 40,
        });
        let idx_app = {
            let st = Arc::clone(&idx_state);
            spawn_http_mock(move |_method, target, _headers, _body| {
                let st = Arc::clone(&st);
                Box::pin(async move {
                    let path = target.split('?').next().unwrap_or(target.as_str());
                    if path == "/" || path == "/api" {
                        let xml = st.rss_xml.lock().unwrap().clone();
                        return (
                            200,
                            vec![("Content-Type".into(), "application/xml".into())],
                            xml.into_bytes(),
                        );
                    }
                    if path == "/ajax.php" {
                        let action = query_param(&target, "action").unwrap_or_default();
                        if action == "browse" {
                            return (
                                200,
                                vec![("Content-Type".into(), "application/json".into())],
                                br#"{"status":"success","response":{"results":[]}}"#.to_vec(),
                            );
                        }
                        let id = query_param(&target, "id").unwrap_or_default();
                        if id == "9001" && st.delay_9001_ms > 0 {
                            tokio::time::sleep(std::time::Duration::from_millis(st.delay_9001_ms))
                                .await;
                        }
                        if let Some(bytes) = st.torrents.get(&id) {
                            return (
                                200,
                                vec![("Content-Type".into(), "application/x-bittorrent".into())],
                                bytes.clone(),
                            );
                        }
                    }
                    (404, vec![], b"missing".to_vec())
                })
            })
        };
        let idx_url = idx_app.await;

        let make_cfg = || {
            let mut cfg = test_runtime_cfg(&tmp.0);
            cfg.storage.download_roots = vec![dl_root.clone()];
            cfg.modules.racer = true;
            cfg.racer.listen_only = false;
            cfg.modules.indexers = true;
            cfg.modules.bt_external = true;
            cfg.modules.media_movies = true;
            cfg.media.movie_root = movie_root.clone();
            cfg.media.movie_automation_enabled = true;
            cfg.media.movie_automation_dry_run = false;
            cfg.media.movie_download_category = "movies".to_string();
            cfg.clients = ExternalClientsConfig {
                default_backend: TransferBackendKind::Qbittorrent,
                qbittorrent: Some(QbittorrentConfig {
                    id: Some("qbit-primary".into()),
                    url: qb_prim_url.clone(),
                    ..Default::default()
                }),
                qbittorrent_instances: vec![QbittorrentConfig {
                    id: Some("qbit-mirror".into()),
                    url: qb_mir_url.clone(),
                    ..Default::default()
                }],
                ..Default::default()
            };
            cfg.indexers = vec![
                IndexerConfig {
                    id: "mockgazelle".into(),
                    name: "MockGazelle".into(),
                    kind: IndexerKind::Gazelle,
                    url: idx_url.clone(),
                    api_key: Some(SecretString::new("gz-key")),
                    hunt_enabled: false,
                    ignore_env_proxy: Some(true),
                    ..Default::default()
                },
                IndexerConfig {
                    id: "mocktorznab".into(),
                    name: "MockTorznab".into(),
                    kind: IndexerKind::Torznab,
                    url: format!("{idx_url}/api"),
                    api_key: Some(SecretString::new("tz-key")),
                    categories: vec![2000],
                    ignore_env_proxy: Some(true),
                    ..Default::default()
                },
            ];
            cfg
        };

        // ---- Boot 1 ----
        let (a_prim_ref, mir_job_id, drop_rev_1, drop_job_id, unbound_ck) = {
            let rt = MonarrRuntime::build(make_cfg()).await?;
            rt.registry.start_enabled().await;
            let _ = rt.transfers.poll_delta_completions().await;
            let mut rx = rt.events.subscribe();

            let now = Utc::now();
            rt.db
                .upsert_catalog_item(&CatalogItem {
                    id: "radarr:9990601".into(),
                    kind: MediaKind::Movie,
                    title: "W06 Runtime Film".into(),
                    year: Some(2026),
                    external_id: None,
                    monitored: true,
                    quality_profile: "default".into(),
                    root_path: movie_root.join("W06 Runtime Film (2026)"),
                    status: "wanted".into(),
                    metadata_json: serde_json::json!({
                        "tmdb_id": 9990601,
                        "minimum_availability": "released",
                        "digital_release": (now - chrono::Duration::days(30)).to_rfc3339(),
                        "runtime": 110
                    }),
                    created_at: now,
                    updated_at: now,
                })
                .await?;

            // Seed explicit mirror pair across qbit-primary and qbit-mirror (paused mirror untouched).
            rt.db
                .upsert_catalog_item(&CatalogItem {
                    id: "radarr:9990602".into(),
                    kind: MediaKind::Movie,
                    title: "W06 Mirror Film".into(),
                    year: Some(2026),
                    external_id: None,
                    monitored: false,
                    quality_profile: "default".into(),
                    root_path: movie_root.join("W06 Mirror Film (2026)"),
                    status: "wanted".into(),
                    metadata_json: serde_json::json!({"tmdb_id": 9990602}),
                    created_at: now,
                    updated_at: now,
                })
                .await?;
            let prim_b = TransferBinding {
                id: "w06-b-prim".into(),
                info_hash: mirror_hash.clone(),
                catalog_item_id: "radarr:9990602".into(),
                node_ids: vec!["movie:radarr:9990602".into()],
                indexer_id: Some("mockgazelle".into()),
                release_title: "W06.Mirror.Film.2026.1080p".into(),
                grab_score: Some(100),
                grab_cf_score: 0,
                grab_explanation: serde_json::json!({}),
                state: TransferBindingState::Snatched,
                hnr_protected: false,
                blocklisted: false,
                blocklist_reason: None,
                created_at: now,
                updated_at: now,
            };
            let (a_prim, rev_p) = rt
                .db
                .reserve_torrent_target_with_context(
                    TransferBackendKind::Qbittorrent,
                    "qbit-primary",
                    Some("movies".into()),
                    &prim_b,
                    true,
                    false,
                    "manual",
                    Some("mockgazelle"),
                    None,
                )
                .await?;
            rt.db
                .accept_torrent_fenced(
                    &a_prim.job_id,
                    &TransferInfo {
                        id: mirror_hash.clone(),
                        info_hash: mirror_hash.clone(),
                        backend: TransferBackendKind::Qbittorrent,
                        instance_id: "qbit-primary".into(),
                        tags: vec![a_prim.marker()],
                        ..Default::default()
                    },
                    Some(rev_p),
                )
                .await?;
            qb_prim.torrents.lock().unwrap().insert(
                mirror_hash.clone(),
                QbitMockRow {
                    hash: mirror_hash.clone(),
                    name: "W06.Mirror.Film.2026.1080p".into(),
                    tags: vec![a_prim.marker()],
                    paused: false,
                    save_path: dl_root.to_string_lossy().to_string(),
                },
            );

            let mut mir_b = prim_b.clone();
            mir_b.id = "w06-b-mir".into();
            let (a_mir, rev_m) = rt
                .db
                .reserve_torrent_target_with_context(
                    TransferBackendKind::Qbittorrent,
                    "qbit-mirror",
                    Some("movies".into()),
                    &mir_b,
                    true,
                    false,
                    "manual",
                    Some("mockgazelle"),
                    None,
                )
                .await?;
            rt.db
                .accept_torrent_fenced(
                    &a_mir.job_id,
                    &TransferInfo {
                        id: mirror_hash.clone(),
                        info_hash: mirror_hash.clone(),
                        backend: TransferBackendKind::Qbittorrent,
                        instance_id: "qbit-mirror".into(),
                        tags: vec![a_mir.marker()],
                        state: TransferState::Paused,
                        ..Default::default()
                    },
                    Some(rev_m),
                )
                .await?;
            qb_mir.torrents.lock().unwrap().insert(
                mirror_hash.clone(),
                QbitMockRow {
                    hash: mirror_hash.clone(),
                    name: "W06.Mirror.Film.2026.1080p".into(),
                    tags: vec![a_mir.marker()],
                    paused: true,
                    save_path: dl_root.to_string_lossy().to_string(),
                },
            );

            // Configure RacerStore filters: immediate filter (race/drop/unbound) & delayed filter (1s).
            let immediate_flt = AutobrrFilterConfig {
                id: Some("w06-flt-imm".into()),
                name: "W06 Immediate".into(),
                enabled: true,
                priority: 10,
                tracker: Some("mockgazelle".into()),
                exclude_regex: Some("Delayed".into()),
                ..Default::default()
            };
            rt.racer_store
                .upsert_filter(&RacerFilterRow {
                    id: "w06-flt-imm".into(),
                    name: "W06 Immediate".into(),
                    enabled: true,
                    priority: 10,
                    filter_json: serde_json::to_value(&immediate_flt).unwrap(),
                    updated_at: now,
                })
                .await?;
            rt.racer_store
                .upsert_action(RacerActionUpsert {
                    id: Some("w06-act-imm".into()),
                    filter_id: "w06-flt-imm".into(),
                    name: "Send Primary".into(),
                    action_type: "transfer_client".into(),
                    enabled: true,
                    priority: 1,
                    continue_on_error: false,
                    delay_secs: 0,
                    max_grabs_per_hour: None,
                    retry_max: 2,
                    retry_backoff_secs: 0,
                    config_json: serde_json::json!({
                        "backend_id": "qbit-primary",
                        "preferred_backend": "qbittorrent",
                        "category": "movies"
                    }),
                    api_key: None,
                })
                .await?;

            let delayed_flt = AutobrrFilterConfig {
                id: Some("w06-flt-delay".into()),
                name: "W06 Delayed".into(),
                enabled: true,
                priority: 5,
                tracker: Some("mockgazelle".into()),
                title_regex: Some("Delayed".into()),
                ..Default::default()
            };
            rt.racer_store
                .upsert_filter(&RacerFilterRow {
                    id: "w06-flt-delay".into(),
                    name: "W06 Delayed".into(),
                    enabled: true,
                    priority: 5,
                    filter_json: serde_json::to_value(&delayed_flt).unwrap(),
                    updated_at: now,
                })
                .await?;
            rt.racer_store
                .upsert_action(RacerActionUpsert {
                    id: Some("w06-act-delay".into()),
                    filter_id: "w06-flt-delay".into(),
                    name: "Delayed Send".into(),
                    action_type: "transfer_client".into(),
                    enabled: true,
                    priority: 1,
                    continue_on_error: false,
                    delay_secs: 1,
                    max_grabs_per_hour: None,
                    retry_max: 0,
                    retry_backoff_secs: 0,
                    config_json: serde_json::json!({
                        "backend_id": "qbit-primary",
                        "preferred_backend": "qbittorrent",
                        "category": "movies"
                    }),
                    api_key: None,
                })
                .await?;
            rt.racer_store.set_listen_only(false).await?;
            rt.racer.reload_from_store().await?;

            // 1. Race hashless IRC action against RSS sync + manual grab -> exactly 1 client acceptance.
            let manual_cand = ReleaseCandidate {
                id: "man-9001".into(),
                indexer_id: "mocktorznab".into(),
                indexer_name: "MockTorznab".into(),
                title: "W06.Runtime.Film.2026.1080p.WEB-DL".into(),
                download_url: format!("{idx_url}/ajax.php?action=download&id=9001"),
                info_hash: Some(hash_race.clone()),
                size_bytes: 4_000_000_000,
                seeders: Some(25),
                leechers: Some(2),
                is_freeleech: true,
                download_volume_factor: 0.0,
                upload_volume_factor: 1.0,
                published_at: Some(now),
                categories: vec![2000],
                imdb_id: None,
                tmdb_id: Some(9990601),
                tvdb_id: None,
                protocol: "torrent".into(),
                extra: Default::default(),
            };
            let rt_rss = Arc::clone(&rt);
            let rt_man = Arc::clone(&rt);
            assert!(rt
                .racer
                .process_announce(IrcAnnounce {
                    tracker: "mockgazelle".into(),
                    title: "W06.Runtime.Film.2026.1080p.WEB-DL".into(),
                    download_url: "irc://mockgazelle/torrent/9001".into(),
                    size_bytes: 4_000_000_000,
                    is_freeleech: true,
                    metadata: None,
                })
                .is_some());
            let (rss_res, man_res, (irc_status, irc_detail)) = tokio::join!(
                rt_rss.media.run_movie_rss_sync_cycle(Some(false)),
                rt_man
                    .media
                    .grab_candidate(&manual_cand, Some("movies".into())),
                wait_for_racer_action(&mut rx, "W06.Runtime.Film.2026.1080p.WEB-DL")
            );
            let rss_grabbed = rss_res.as_ref().map(|r| r.grabbed.len()).unwrap_or(0);
            let man_ok = usize::from(man_res.is_ok());
            let irc_ok = usize::from(irc_status == "succeeded");
            assert_eq!(
                rss_grabbed + man_ok + irc_ok,
                1,
                "exactly one producer wins race (rss={rss_res:?}, man={man_res:?}, irc=({irc_status}, {irc_detail:?}))"
            );
            assert_eq!(qb_prim.add_accepts.load(Ordering::SeqCst), 1);

            // Replaying known-hash announce on the same release creates 0 extra client acceptances.
            assert!(rt
                .racer
                .process_announce(IrcAnnounce {
                    tracker: "mockgazelle".into(),
                    title: "W06.Runtime.Film.2026.1080p.WEB-DL.REPLAY".into(),
                    download_url: format!("irc://mockgazelle/hash/{hash_race}"),
                    size_bytes: 4_000_000_000,
                    is_freeleech: true,
                    metadata: Some(BtnAnnounceMetadata {
                        info_hash: Some(hash_race.clone()),
                        ..Default::default()
                    }),
                })
                .is_some());
            let (replay_status, _) =
                wait_for_racer_action(&mut rx, "W06.Runtime.Film.2026.1080p.WEB-DL.REPLAY").await;
            assert!(
                matches!(replay_status.as_str(), "duplicate" | "rejected"),
                "unexpected replay status: {replay_status}"
            );
            assert_eq!(qb_prim.add_accepts.load(Ordering::SeqCst), 1);

            // 2. Inject durable blocklist while delayed IRC action waits -> 0 client acceptances.
            assert!(rt
                .racer
                .process_announce(IrcAnnounce {
                    tracker: "mockgazelle".into(),
                    title: "W06.Delayed.Block.2026.1080p.WEB-DL".into(),
                    download_url: "irc://mockgazelle/torrent/9002".into(),
                    size_bytes: 4_000_000_000,
                    is_freeleech: true,
                    metadata: None,
                })
                .is_some());
            tokio::time::sleep(std::time::Duration::from_millis(80)).await;
            let (wait_ck, _, _) = Database::canonical_release_identity(
                Some(&hash_wait),
                None,
                Some("mockgazelle"),
                Some("irc://mockgazelle/torrent/9002"),
                Some("W06.Delayed.Block.2026.1080p.WEB-DL"),
            );
            rt.db
                .commit_blocklist_decision(
                    &hash_wait,
                    "injected mid-wait block",
                    None,
                    None,
                    None,
                    None,
                    Some(&wait_ck),
                    Some("tid:mockgazelle:9002"),
                    Some("W06.Delayed.Block.2026.1080p.WEB-DL"),
                    false,
                )
                .await?;
            let (wait_status, _) =
                wait_for_racer_action(&mut rx, "W06.Delayed.Block.2026.1080p.WEB-DL").await;
            assert_eq!(wait_status, "rejected");
            assert_eq!(qb_prim.add_accepts.load(Ordering::SeqCst), 1);

            // 3. Dropped add reply with retry_max=2: deliver on qbit-primary but drop HTTP reply ->
            //    Unknown committed, blind retry withheld (add_requests increases by exactly 1).
            let adds_before_drop = qb_prim.add_requests.load(Ordering::SeqCst);
            qb_prim.deliver_when_dropping.store(true, Ordering::SeqCst);
            qb_prim.drop_next_add_reply.store(true, Ordering::SeqCst);
            assert!(rt
                .racer
                .process_announce(IrcAnnounce {
                    tracker: "mockgazelle".into(),
                    title: "W06.DropReply.2026.1080p.WEB-DL".into(),
                    download_url: "irc://mockgazelle/torrent/9003".into(),
                    size_bytes: 4_000_000_000,
                    is_freeleech: true,
                    metadata: None,
                })
                .is_some());
            let (drop_status, _) =
                wait_for_racer_action(&mut rx, "W06.DropReply.2026.1080p.WEB-DL").await;
            assert_eq!(drop_status, "failed");
            assert_eq!(
                qb_prim.add_requests.load(Ordering::SeqCst),
                adds_before_drop + 1,
                "lost add reply must withhold blind retries"
            );
            let drop_att = rt
                .db
                .torrent_attempt(&hash_drop)
                .await?
                .expect("unknown drop attempt persisted");
            let (drop_rev_1, sub_state) = rt
                .db
                .attempt_claim_revision(&drop_att.job_id)
                .await?
                .unwrap();
            assert_eq!(sub_state, "unknown");
            assert!(drop_att.remote_id.is_none());

            // Pre-compute canonical key for unbound blocklist seeded in Boot 2.
            let (unbound_ck, _, _) = Database::canonical_release_identity(
                Some(&hash_unbound),
                None,
                Some("mockgazelle"),
                Some("irc://mockgazelle/torrent/9004"),
                Some("W06.Unbound.Blocked.2026.1080p.WEB-DL"),
            );

            let ref_prim = a_prim.reference()?;
            let mir_id = a_mir.job_id.clone();
            let drop_job_id = drop_att.job_id.clone();
            rt.shutdown(std::time::Duration::from_secs(5)).await;
            drop(rt);
            (ref_prim, mir_id, drop_rev_1, drop_job_id, unbound_ck)
        };

        // ---- Restart 1 -> Boot 2 ----
        {
            let rt = MonarrRuntime::build(make_cfg()).await?;
            rt.registry.start_enabled().await;
            let _ = rt.transfers.poll_delta_completions().await;
            let mut rx = rt.events.subscribe();

            // Verify Unknown attempt survived restart; stale revision cannot commit; live inspection adopts gen 1.
            let att_reopened = rt.db.torrent_attempt(&hash_drop).await?.unwrap();
            assert_eq!(att_reopened.job_id, drop_job_id);
            assert_eq!(att_reopened.generation, 1);
            assert!(att_reopened.remote_id.is_none());
            assert!(rt
                .db
                .accept_torrent_fenced(
                    &att_reopened.job_id,
                    &TransferInfo {
                        id: hash_drop.clone(),
                        info_hash: hash_drop.clone(),
                        backend: TransferBackendKind::Qbittorrent,
                        instance_id: "qbit-primary".into(),
                        tags: vec![att_reopened.marker()],
                        ..Default::default()
                    },
                    Some(drop_rev_1 - 1),
                )
                .await
                .is_err());

            let prim_backend = rt
                .transfers
                .backend_for_instance("qbit-primary")
                .await
                .unwrap();
            let live_match = prim_backend
                .list_transfers()
                .await?
                .into_iter()
                .find(|t| {
                    t.info_hash.eq_ignore_ascii_case(&hash_drop)
                        && t.tags.contains(&att_reopened.marker())
                })
                .expect("verified delivered torrent on same qbit-primary instance");
            rt.db
                .accept_torrent_fenced(&att_reopened.job_id, &live_match, Some(drop_rev_1))
                .await?;
            // Replaying stale claim revision after adoption is refused.
            assert!(rt
                .db
                .accept_torrent_fenced(&att_reopened.job_id, &live_match, Some(drop_rev_1))
                .await
                .is_err());
            // Unbound Racer/manual attempt creates zero catalog bindings.
            assert!(rt
                .db
                .find_transfer_bindings_by_hash(&hash_drop)
                .await?
                .is_empty());

            // Scoped blocklist of primary mirror preserves paused explicit mirror on qbit-mirror.
            let (_, affected, newly_blocked, _, _, _) = rt
                .db
                .commit_blocklist_decision(
                    &mirror_hash,
                    "corrupt primary mirror",
                    Some(TransferBackendKind::Qbittorrent),
                    Some("qbit-primary"),
                    Some(a_prim_ref.generation),
                    Some(&a_prim_ref.job_id),
                    None,
                    None,
                    None,
                    true,
                )
                .await?;
            assert_eq!(affected, 1);
            assert!(newly_blocked);
            assert_eq!(qb_mir.delete_requests.load(Ordering::SeqCst), 0);
            let mir_bindings = rt
                .db
                .bindings_for_attempt(&mirror_hash, Some(&mir_job_id))
                .await?;
            assert_eq!(mir_bindings.len(), 1);
            assert!(!mir_bindings[0].blocklisted);
            assert_eq!(mir_bindings[0].state, TransferBindingState::Snatched);

            // Persist durable unbound blocklist across Boot 2 -> Boot 3.
            let (disp, _, newly_unb, _, _, _) = rt
                .db
                .commit_blocklist_decision(
                    &hash_unbound,
                    "bad unbound release",
                    None,
                    None,
                    None,
                    None,
                    Some(&unbound_ck),
                    Some("tid:mockgazelle:9004"),
                    Some("W06.Unbound.Blocked.2026.1080p.WEB-DL"),
                    false,
                )
                .await?;
            assert_eq!(disp, "blocklisted");
            assert!(newly_unb);

            // Switch RSS feed to offer the newly unbound-blocklisted release for Boot 3.
            let pub2 = Utc::now().to_rfc2822();
            *idx_state.rss_xml.lock().unwrap() = format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
  <channel>
    <item>
      <title>W06.Unbound.Blocked.2026.1080p.WEB-DL</title>
      <guid>rss-w06-9004</guid>
      <pubDate>{pub2}</pubDate>
      <link>magnet:?xt=urn:btih:{hash_unbound}</link>
      <enclosure url="magnet:?xt=urn:btih:{hash_unbound}" length="4000000000" type="application/x-bittorrent" />
      <torznab:attr name="infohash" value="{hash_unbound}" />
      <torznab:attr name="seeders" value="30" />
      <torznab:attr name="tmdbid" value="9990601" />
    </item>
  </channel>
</rss>"#
            );
            let _ = &mut rx;
            rt.shutdown(std::time::Duration::from_secs(5)).await;
            drop(rt);
        }

        // ---- Restart 2 -> Boot 3 ----
        {
            let adds_before_boot3 = qb_prim.add_requests.load(Ordering::SeqCst);
            let rt = MonarrRuntime::build(make_cfg()).await?;
            rt.registry.start_enabled().await;
            let _ = rt.transfers.poll_delta_completions().await;
            let mut rx = rt.events.subscribe();

            // Unbound blocklist persists across restarts and defeats IRC, RSS, and manual grabs.
            assert!(rt
                .racer
                .process_announce(IrcAnnounce {
                    tracker: "mockgazelle".into(),
                    title: "W06.Unbound.Blocked.2026.1080p.WEB-DL".into(),
                    download_url: "irc://mockgazelle/torrent/9004".into(),
                    size_bytes: 4_000_000_000,
                    is_freeleech: true,
                    metadata: None,
                })
                .is_some());
            let (blk_irc_status, _) =
                wait_for_racer_action(&mut rx, "W06.Unbound.Blocked.2026.1080p.WEB-DL").await;
            assert_eq!(blk_irc_status, "rejected");

            let rss_boot3 = rt.media.run_movie_rss_sync_cycle(Some(false)).await?;
            assert!(rss_boot3.grabbed.is_empty());

            let manual_blocked = ReleaseCandidate {
                id: "man-9004".into(),
                indexer_id: "mocktorznab".into(),
                indexer_name: "MockTorznab".into(),
                title: "W06.Unbound.Blocked.2026.1080p.WEB-DL".into(),
                download_url: format!("{idx_url}/ajax.php?action=download&id=9004"),
                info_hash: Some(hash_unbound.clone()),
                size_bytes: 4_000_000_000,
                seeders: Some(30),
                leechers: Some(1),
                is_freeleech: true,
                download_volume_factor: 0.0,
                upload_volume_factor: 1.0,
                published_at: Some(Utc::now()),
                categories: vec![2000],
                imdb_id: None,
                tmdb_id: Some(9990601),
                tvdb_id: None,
                protocol: "torrent".into(),
                extra: Default::default(),
            };
            assert!(rt
                .media
                .grab_candidate(&manual_blocked, Some("movies".into()))
                .await
                .is_err());

            assert_eq!(
                qb_prim.add_requests.load(Ordering::SeqCst),
                adds_before_boot3,
                "durable unbound blocklist must defeat all three producers after restart"
            );

            // Replaying stale generation/receipt after 2 restarts is still rejected.
            assert!(rt
                .db
                .accept_torrent_fenced(
                    &drop_job_id,
                    &TransferInfo {
                        id: hash_drop.clone(),
                        info_hash: hash_drop,
                        backend: TransferBackendKind::Qbittorrent,
                        instance_id: "qbit-primary".into(),
                        tags: vec![format!("monarr-{drop_job_id}")],
                        ..Default::default()
                    },
                    Some(drop_rev_1),
                )
                .await
                .is_err());

            rt.shutdown(std::time::Duration::from_secs(5)).await;
            drop(rt);
        }
        Ok(())
    }

    #[tokio::test]
    async fn w06_runtime_transmission_completion_reconciliation_and_dedup() -> Result<()> {
        let tmp = RuntimeTempDir::new("monarr-w06-tx-sync");
        #[derive(Clone)]
        struct TxRow {
            id: i64,
            hash: String,
            name: String,
            status: i64,
            percent_done: f64,
            left_until_done: u64,
            added_date: i64,
            done_date: i64,
        }
        struct TxMockState {
            session_id: String,
            rows: Vec<TxRow>,
        }
        let h_quiet = "aa".repeat(20);
        let h_gen1 = "bb".repeat(20);
        let h_reused = "cc".repeat(20);

        let st = Arc::new(Mutex::new(TxMockState {
            session_id: "tx-runtime-sid-1".into(),
            rows: vec![
                TxRow {
                    id: 1,
                    hash: h_quiet.clone(),
                    name: "Preexisting.Complete.mkv".into(),
                    status: 6,
                    percent_done: 1.0,
                    left_until_done: 0,
                    added_date: 100,
                    done_date: 150,
                },
                TxRow {
                    id: 2,
                    hash: h_gen1.clone(),
                    name: "Active.Release.mkv".into(),
                    status: 4,
                    percent_done: 0.4,
                    left_until_done: 500,
                    added_date: 200,
                    done_date: 0,
                },
            ],
        }));

        let tx_state = Arc::clone(&st);
        let tx_url = spawn_http_mock(move |_method, target, headers, body| {
            let state = Arc::clone(&tx_state);
            Box::pin(async move {
                let path = target.split('?').next().unwrap_or(target.as_str());
                if path != "/transmission/rpc" {
                    return (404, vec![], b"missing".to_vec());
                }
                let guard = state.lock().unwrap();
                let got = headers.get("x-transmission-session-id").map(String::as_str);
                if got != Some(guard.session_id.as_str()) {
                    return (
                        409,
                        vec![
                            ("X-Transmission-Session-Id".into(), guard.session_id.clone()),
                            ("X-Transmission-Rpc-Version".into(), "6.0.1".into()),
                        ],
                        Vec::new(),
                    );
                }
                let req_json: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                let torrents: Vec<Value> = guard
                    .rows
                    .iter()
                    .map(|r| {
                        serde_json::json!({
                            "id": r.id,
                            "hashString": r.hash,
                            "name": r.name,
                            "status": r.status,
                            "error": 0,
                            "downloadDir": "/downloads/movies",
                            "leftUntilDone": r.left_until_done,
                            "percentDone": r.percent_done,
                            "addedDate": r.added_date,
                            "doneDate": r.done_date,
                            "metadataPercentComplete": 1.0,
                            "haveUnchecked": 0,
                        })
                    })
                    .collect();
                let resp = serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": req_json["id"],
                    "result": { "torrents": torrents }
                });
                (
                    200,
                    vec![("Content-Type".into(), "application/json".into())],
                    serde_json::to_vec(&resp).unwrap(),
                )
            })
        })
        .await;

        let make_cfg = || {
            let mut cfg = test_runtime_cfg(&tmp.0);
            cfg.modules.bt_external = true;
            cfg.clients = ExternalClientsConfig {
                default_backend: TransferBackendKind::Transmission,
                enable_delta_sync: false,
                transmission: Some(TransmissionConfig {
                    url: format!("{tx_url}/transmission/rpc"),
                    username: None,
                    password: None,
                    read_only: false,
                    path_mappings: Vec::new(),
                }),
                ..Default::default()
            };
            cfg
        };

        // Boot 1: quiet initial snapshot, session rotation, single Gen-1 completion, duplicate suppression.
        {
            let rt = MonarrRuntime::build(make_cfg()).await?;
            let b0 = rt.transfers.poll_delta_completions().await?;
            assert!(
                b0.is_empty(),
                "quiet initial Transmission snapshot must emit 0 completions"
            );

            // A live client configuration update replaces adapter handles.
            // Preserve the first poll's incomplete state across that change.
            rt.reconcile_external_transfer_backends(&make_cfg()).await?;
            {
                let mut g = st.lock().unwrap();
                g.session_id = "tx-runtime-sid-2".into();
                g.rows[1].status = 6;
                g.rows[1].percent_done = 1.0;
                g.rows[1].left_until_done = 0;
                g.rows[1].done_date = 250;
            }
            let b1 = rt.transfers.poll_delta_completions().await?;
            assert_eq!(b1.iter().filter(|t| t.info_hash == h_gen1).count(), 1);

            // Re-poll suppresses duplicate completion.
            let b2 = rt.transfers.poll_delta_completions().await?;
            assert!(b2.is_empty());

            rt.shutdown(std::time::Duration::from_secs(5)).await;
            drop(rt);
        }

        // Boot 2: persisted Transmission checkpoint suppresses restart replay;
        // numeric ID 1 reuse and Gen-2 done_date re-completion both reconcile cleanly once.
        {
            let rt = MonarrRuntime::build(make_cfg()).await?;
            let b_restart = rt.transfers.poll_delta_completions().await?;
            assert!(
                b_restart.is_empty(),
                "restarted Transmission sync must suppress prior completed hashes"
            );

            {
                let mut g = st.lock().unwrap();
                g.rows[0] = TxRow {
                    id: 1,
                    hash: h_reused.clone(),
                    name: "Reused.Id.Release.mkv".into(),
                    status: 6,
                    percent_done: 1.0,
                    left_until_done: 0,
                    added_date: 300,
                    done_date: 350,
                };
                g.rows[1].done_date = 400;
            }
            let b_next = rt.transfers.poll_delta_completions().await?;
            let hashes: Vec<String> = b_next.into_iter().map(|t| t.info_hash).collect();
            assert!(hashes.contains(&h_reused));
            assert!(hashes.contains(&h_gen1));

            rt.shutdown(std::time::Duration::from_secs(5)).await;
            drop(rt);
        }
        Ok(())
    }

    #[test]
    fn auto004_canonical_tracker_domain_maps_short_keys() {
        assert_eq!(canonical_tracker_domain("btn"), "broadcasthe.net");
        assert_eq!(canonical_tracker_domain("PTP"), "passthepopcorn.me");
        assert_eq!(canonical_tracker_domain("hdb"), "hdbits.org");
        assert_eq!(canonical_tracker_domain("fl"), "filelist.io");
        assert_eq!(
            canonical_tracker_domain("custom.tracker.tld"),
            "custom.tracker.tld"
        );
    }

    #[tokio::test]
    async fn rc03_cli_mode_spawns_no_background_tasks_and_rc07_bind_override_wins() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = dir.path().to_path_buf();
        cfg.general.db_path = Some(dir.path().join("monarr.db"));
        cfg.modules.web = false;
        cfg.globe.auto_detect_wan_home = true;
        cfg.globe.home_lat = None;
        cfg.globe.home_lon = None;
        let rt = MonarrRuntime::build(cfg.clone()).await.expect("cli build");
        assert!(
            rt.core_tasks.lock().await.is_empty(),
            "RuntimeBuildMode::Cli must not spawn daemon background workers"
        );
        rt.db
            .set_kv(
                "runtime:config_overlay",
                &json!({ "web": { "bind_addr": "0.0.0.0:8787" } }),
            )
            .await
            .expect("seed overlay");
        rt.shutdown(std::time::Duration::from_secs(2)).await;
        drop(rt);

        let rt_serve =
            MonarrRuntime::build_for_serve_with_bind(cfg, Some("127.0.0.1:0".to_string()))
                .await
                .expect("serve build with bind override");
        assert_eq!(rt_serve.config.read().await.web.bind_addr, "127.0.0.1:0");
        rt_serve.shutdown(std::time::Duration::from_secs(2)).await;
    }

    #[test]
    fn rc18_overlay_field_level_merge_never_fails_open_safety_lock() {
        let mut cfg = MonarrConfig::default();
        cfg.general.lock_runtime_mutations = false;
        let prepared = json!({
            "general": { "lock_runtime_mutations": true },
            "web": { "bind_addr": 12345 }
        });
        let err = cfg
            .apply_json_patch(&prepared)
            .expect_err("invalid web.bind_addr type should fail full patch");
        apply_overlay_field_level_fail_closed(&mut cfg, &prepared, &err)
            .expect("field-level fallback succeeds");
        assert!(
            cfg.general.lock_runtime_mutations,
            "lock_runtime_mutations must never fail open"
        );
    }

    #[tokio::test]
    async fn rc13_resolve_config_vault_placeholders_covers_all_remaining_fields() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = Database::open(&dir.path().join("monarr.db")).expect("open db");
        let vault =
            SecretVault::load_or_init_at_path(&dir.path().join(".vault.key")).expect("vault");
        let (ct, nonce) = vault.seal("test.k", "resolved-val").expect("seal");
        db.upsert_vault_secret("test.k", &ct, &nonce, "Test", "****")
            .await
            .expect("upsert");

        let mut cfg = MonarrConfig::default();
        let tmpl = "${secret:test.k}";
        cfg.crossseed.webhook_secret = Some(SecretString::new(tmpl));
        cfg.racer.irc_bridge.password = Some(SecretString::new(tmpl));
        cfg.racer
            .irc_networks
            .push(monarr_core::config::IrcNetworkConfig {
                name: "test".into(),
                server: "irc.example.invalid".into(),
                sasl_password: Some(SecretString::new(tmpl)),
                invite_command: Some(SecretString::new(tmpl)),
                ..Default::default()
            });
        cfg.arr.feeds.oauth.client_secret = SecretString::new(tmpl);
        cfg.horizon.curator.api_key = Some(SecretString::new(tmpl));
        cfg.email.password = Some(SecretString::new(tmpl));
        cfg.email.muddlemail_provision_token = Some(SecretString::new(tmpl));
        cfg.arr
            .notifications
            .channels
            .push(monarr_core::config::NotificationChannelConfig {
                name: "Test".into(),
                kind: "webhook".into(),
                target: "https://example.invalid/hook".into(),
                webhook_secret: Some(SecretString::new(tmpl)),
                ..Default::default()
            });

        resolve_config_vault_placeholders(&db, &vault, &mut cfg).await;

        assert_eq!(
            cfg.crossseed
                .webhook_secret
                .as_ref()
                .map(SecretString::expose_secret),
            Some("resolved-val")
        );
        assert_eq!(
            cfg.racer
                .irc_bridge
                .password
                .as_ref()
                .map(SecretString::expose_secret),
            Some("resolved-val")
        );
        assert_eq!(
            cfg.racer.irc_networks[0]
                .sasl_password
                .as_ref()
                .map(SecretString::expose_secret),
            Some("resolved-val")
        );
        assert_eq!(
            cfg.racer.irc_networks[0]
                .invite_command
                .as_ref()
                .map(SecretString::expose_secret),
            Some("resolved-val")
        );
        assert_eq!(
            cfg.arr.feeds.oauth.client_secret.expose_secret(),
            "resolved-val"
        );
        assert_eq!(
            cfg.horizon
                .curator
                .api_key
                .as_ref()
                .map(SecretString::expose_secret),
            Some("resolved-val")
        );
        assert_eq!(
            cfg.email.password.as_ref().map(SecretString::expose_secret),
            Some("resolved-val")
        );
        assert_eq!(
            cfg.email
                .muddlemail_provision_token
                .as_ref()
                .map(SecretString::expose_secret),
            Some("resolved-val")
        );
        assert_eq!(
            cfg.arr.notifications.channels[0]
                .webhook_secret
                .as_ref()
                .map(SecretString::expose_secret),
            Some("resolved-val")
        );
    }

    #[tokio::test]
    async fn wave1_serve_fails_closed_on_missing_auth_secret_rehydrates_vault_and_writes_bootstrap_token(
    ) {
        let dir = std::env::temp_dir().join(format!("monarr-wave1-boot-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        // 1. REL-C1: Serve mode MUST fail closed when an inbound auth `${secret:*}` placeholder
        //    is missing in secrets_vault (never silently downgrading to None / unauthenticated).
        let mut bad_cfg = MonarrConfig::default();
        bad_cfg.general.data_dir = dir.join("missing-slot");
        bad_cfg.web.bind_addr = "127.0.0.1:0".into();
        bad_cfg.web.auth_token = Some(SecretString::new("${secret:web.auth_token}"));
        let err = match MonarrRuntime::build_for_serve(bad_cfg).await {
            Ok(_) => panic!("Serve mode must fail closed on missing inbound auth secret slot"),
            Err(e) => e,
        };
        assert!(
            matches!(err, MonarrError::Config(ref m) if m.contains("web.auth_token")),
            "expected Config error citing web.auth_token, got: {err:?}"
        );

        // 2. REL-M1: Fresh native `monarr serve` with no auth_token and 0 users generates 0600
        //    `<data_dir>/bootstrap.token` and reloads it idempotently on restart.
        let fresh_dir = dir.join("fresh-serve");
        let mut fresh_cfg = MonarrConfig::default();
        fresh_cfg.general.data_dir = fresh_dir.clone();
        fresh_cfg.web.bind_addr = "0.0.0.0:0".into();
        fresh_cfg.web.auth_token = None;
        let rt1 = MonarrRuntime::build_for_serve(fresh_cfg.clone())
            .await
            .expect("first-boot serve with bootstrap.token should pass non-loopback bind check");
        let tok_path = fresh_dir.join("bootstrap.token");
        assert!(tok_path.is_file(), "bootstrap.token must be created");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::symlink_metadata(&tok_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "bootstrap.token must be 0600");
        }
        let disk_tok = std::fs::read_to_string(&tok_path)
            .unwrap()
            .trim()
            .to_string();
        assert_eq!(disk_tok.len(), 64);
        assert_eq!(
            rt1.config
                .read()
                .await
                .web
                .auth_token
                .as_ref()
                .map(SecretString::expose_secret),
            Some(disk_tok.as_str())
        );

        // 3. REL-H1 & Seam 2: Storing web.auth_token, mcp.auth_token, web.lidarr_compat_api_key,
        //    and horizon.curator.api_key via secrets_set persists to Vault and rehydrates BEFORE
        //    validate_web_bind_security on restart (even after bootstrap.token is removed).
        for (slot, fixture_val) in [
            ("web.auth_token", "fixture-web"),
            ("mcp.auth_token", "fixture-mcp"),
            ("web.lidarr_compat_api_key", "fixture-lidarr"),
            ("horizon.curator.api_key", "fixture-curator"),
        ] {
            let res = rt1
                .cp_secrets_set(slot, serde_json::json!({ "value": fixture_val }))
                .await
                .unwrap_or_else(|e| panic!("secrets_set({slot}) failed: {e}"));
            assert_eq!(res["wired"], true, "slot {slot} must wire live");
        }
        let _ = rt1.shutdown(std::time::Duration::from_secs(2)).await;
        drop(rt1);
        std::fs::remove_file(&tok_path).unwrap();

        let rt2 = MonarrRuntime::build_for_serve(fresh_cfg).await.expect(
            "rehydrated vault web.auth_token must satisfy non-loopback validate_web_bind_security",
        );
        {
            let c2 = rt2.config.read().await;
            assert_eq!(
                c2.web.auth_token.as_ref().map(SecretString::expose_secret),
                Some("fixture-web")
            );
            assert_eq!(
                c2.mcp.auth_token.as_ref().map(SecretString::expose_secret),
                Some("fixture-mcp")
            );
            assert_eq!(
                c2.web
                    .lidarr_compat_api_key
                    .as_ref()
                    .map(SecretString::expose_secret),
                Some("fixture-lidarr")
            );
            assert_eq!(
                c2.horizon
                    .curator
                    .api_key
                    .as_ref()
                    .map(SecretString::expose_secret),
                Some("fixture-curator")
            );
        }
        assert!(
            !tok_path.exists(),
            "bootstrap.token must not be regenerated when Vault web.auth_token rehydrated"
        );
        let _ = rt2.shutdown(std::time::Duration::from_secs(2)).await;
        drop(rt2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn nas_mediacenter_sidecar_bridge_activates_only_when_ui_merge_enabled_and_urls_omitted() {
        let mut public_default = monarr_core::config::WebConfig::default();
        assert!(!public_default.assistant_allow_ui_merge);
        super::bridge_mediacenter_sidecar_defaults(&mut public_default);
        assert!(public_default.assistant_url.is_none());
        assert!(!public_default.assistant_auto_triage);
        assert!(public_default.tv_gateway_url.is_none());

        let mut mediacenter_locked = monarr_core::config::WebConfig {
            assistant_allow_ui_merge: true,
            ..Default::default()
        };
        super::bridge_mediacenter_sidecar_defaults(&mut mediacenter_locked);
        assert_eq!(
            mediacenter_locked.assistant_url.as_deref(),
            Some("http://127.0.0.1:8788")
        );
        assert!(mediacenter_locked.assistant_auto_triage);
        assert_eq!(
            mediacenter_locked.tv_gateway_url.as_deref(),
            Some("http://127.0.0.1:8765")
        );

        let mut explicit_custom = monarr_core::config::WebConfig {
            assistant_allow_ui_merge: true,
            assistant_url: Some("http://127.0.0.1:18788".to_string()),
            assistant_auto_triage: false,
            tv_gateway_url: Some("http://127.0.0.1:18765".to_string()),
            ..Default::default()
        };
        super::bridge_mediacenter_sidecar_defaults(&mut explicit_custom);
        assert_eq!(
            explicit_custom.assistant_url.as_deref(),
            Some("http://127.0.0.1:18788")
        );
        assert!(!explicit_custom.assistant_auto_triage);
        assert_eq!(
            explicit_custom.tv_gateway_url.as_deref(),
            Some("http://127.0.0.1:18765")
        );
    }

    #[cfg(feature = "bt-external")]
    #[tokio::test]
    async fn wave2_toml_require_vpn_bound_wires_into_runtime_qbit_submission_gate() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let dir =
            std::env::temp_dir().join(format!("monarr-wave2-vpn-toml-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        let current_iface = Arc::new(std::sync::Mutex::new(String::new()));
        let add_hits = Arc::new(AtomicUsize::new(0));
        let added = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let iface_prefs = Arc::clone(&current_iface);
        let add_hits_srv = Arc::clone(&add_hits);
        let added_srv = Arc::clone(&added);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let iface_c = Arc::clone(&iface_prefs);
                let hits_c = Arc::clone(&add_hits_srv);
                let added_c = Arc::clone(&added_srv);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let (ct, body) = if req.contains("/api/v2/auth/login") {
                        ("text/plain", "Ok.".to_string())
                    } else if req.contains("/api/v2/app/version") {
                        ("text/plain", "v5.1.2".to_string())
                    } else if req.contains("/api/v2/app/webapiVersion") {
                        ("text/plain", "2.11.4".to_string())
                    } else if req.contains("/api/v2/app/buildInfo") {
                        (
                            "application/json",
                            r#"{"libtorrent":"2.0.11.0"}"#.to_string(),
                        )
                    } else if req.contains("/api/v2/app/preferences") {
                        let iface = iface_c.lock().unwrap().clone();
                        (
                            "application/json",
                            serde_json::json!({
                                "current_network_interface": iface,
                                "anonymous_mode": false,
                                "dht": false,
                                "pex": false,
                                "lsd": false
                            })
                            .to_string(),
                        )
                    } else if req.contains("/api/v2/app/networkInterfaceList") {
                        (
                            "application/json",
                            r#"[{"id":"eth0","name":"eth0"},{"id":"wg0","name":"wg0"}]"#
                                .to_string(),
                        )
                    } else if req.contains("/api/v2/app/networkInterfaceAddressList") {
                        ("application/json", r#"["10.64.0.2"]"#.to_string())
                    } else if req.contains("/api/v2/transfer/info") {
                        (
                            "application/json",
                            r#"{"connection_status":"connected"}"#.to_string(),
                        )
                    } else if req.contains("/api/v2/torrents/add") {
                        hits_c.fetch_add(1, Ordering::SeqCst);
                        added_c.store(true, Ordering::SeqCst);
                        ("text/plain", "Ok.".to_string())
                    } else if req.contains("/api/v2/torrents/info")
                        && added_c.load(Ordering::SeqCst)
                    {
                        (
                            "application/json",
                            r#"[{"hash":"e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1","name":"Test.Torrent","state":"downloading","progress":0.0,"save_path":"/downloads"}]"#.to_string(),
                        )
                    } else {
                        ("application/json", "[]".to_string())
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let toml_raw = format!(
            r#"
[general]
data_dir = "{data_dir}"
lock_runtime_mutations = false

[modules]
bt_external = true
web = false

[clients.qbittorrent]
id = "vpn-primary"
url = "http://{addr}"
require_vpn_bound = true
require_vpn_interface = "wg0"
"#,
            data_dir = dir.display()
        );
        let cfg = MonarrConfig::from_toml_str(&toml_raw).expect("parse TOML with VPN policy");
        assert!(cfg.clients.qbittorrent.as_ref().unwrap().require_vpn_bound);
        assert_eq!(
            cfg.clients
                .qbittorrent
                .as_ref()
                .unwrap()
                .require_vpn_interface
                .as_deref(),
            Some("wg0")
        );

        let rt = MonarrRuntime::build(cfg).await.expect("build runtime");
        let req =
            monarr_core::AddTransferRequest::from_source(monarr_core::TransferSource::Magnet(
                "magnet:?xt=urn:btih:e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1".into(),
            ));

        // 1. Unbound qBittorrent fails closed under TOML `require_vpn_bound = true`.
        let unbound_err = rt
            .add_manual_torrent(req.clone(), monarr_core::QbitAddOptions::default())
            .await
            .expect_err("Unbound qBittorrent must be blocked when require_vpn_bound = true");
        assert!(
            matches!(unbound_err, MonarrError::Policy(_)),
            "expected Policy error for Unbound qBit, got: {unbound_err:?}"
        );
        assert_eq!(add_hits.load(Ordering::SeqCst), 0);

        // 2. Wrong interface (`eth0`) also fails closed under `require_vpn_interface = "wg0"`.
        *current_iface.lock().unwrap() = "eth0".into();
        let mismatch_err = rt
            .add_manual_torrent(req.clone(), monarr_core::QbitAddOptions::default())
            .await
            .expect_err("Mismatched VPN interface must be blocked");
        assert!(
            matches!(mismatch_err, MonarrError::Policy(_)),
            "expected Policy error for mismatched interface, got: {mismatch_err:?}"
        );
        assert_eq!(add_hits.load(Ordering::SeqCst), 0);

        // 3. Bound to `wg0` and connected succeeds through TransferBackend::add_transfer.
        *current_iface.lock().unwrap() = "wg0".into();
        monarr_core::TransferBackend::add_transfer(&rt.transfers, req)
            .await
            .expect("wg0 bound connected submission should succeed");
        assert_eq!(add_hits.load(Ordering::SeqCst), 1);

        srv.abort();
        let _ = rt.shutdown(std::time::Duration::from_secs(2)).await;
        drop(rt);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
