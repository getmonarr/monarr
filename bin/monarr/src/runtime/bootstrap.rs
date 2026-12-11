#[allow(unused_imports)]
use super::*;

impl MonarrRuntime {
    pub async fn build(mut cfg: MonarrConfig) -> Result<Arc<Self>> {
        cfg.rebase_default_data_paths();
        let db_path = cfg.resolved_db_path();
        let db = Database::open(&db_path)?;
        let telemetry_db = monarr_db::TelemetryDb::open_sibling(&db_path)?;
        let key_file_env = std::env::var("MONARR_VAULT_KEY_FILE").ok();
        let key_env = std::env::var("MONARR_VAULT_KEY").ok();
        let (vault, vault_key_source) = init_persistent_vault(
            &cfg.general.data_dir,
            key_file_env.as_deref(),
            key_env.as_deref(),
        )?;
        resolve_config_vault_placeholders(&db, &vault, &mut cfg).await;
        let mut base_config = cfg.clone();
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
        if let Ok(Some(val)) = db.get_kv("runtime:config_overlay").await {
            let prepared = prepare_overlay_for_apply(&val, &cfg);
            if let Err(e) = cfg.apply_json_patch(&prepared) {
                warn!(error = %e, "ignoring invalid persisted runtime:config_overlay");
            }
        }
        crate::transition::hydrate_vault_secrets_into_config(&db, &vault, &mut cfg).await;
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
            if let Ok(routes) = serde_json::from_value::<
                std::collections::BTreeMap<String, monarr_core::TransferBackendKind>,
            >(val)
            {
                cfg.clients.tracker_routes = routes;
            }
        }
        if let Ok(Some(val)) = db.get_kv("clients:default_backend").await {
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
        let memory_budget = ContainerMemoryBudget::detect();
        let admission = SharedAdmissionController::new(&memory_budget);
        let http_pool = HttpClientPool::default();
        let events = EventBus::default();
        let root_cancel = CancellationToken::new();
        let core_cancel = CancellationToken::new();
        let mut core_tasks: Vec<(&'static str, tokio::task::JoinHandle<()>)> = Vec::new();
        let email_events = events.clone();
        let triage_events = events.clone();
        let defer_events = events.clone();
        let globe = crate::globe::GlobeService::init(&cfg);
        if cfg.globe.auto_detect_wan_home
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

        #[cfg(feature = "indexers")]
        let indexers = {
            let hub = IndexerHub::from_configs_and_arr_with_proxy(
                &cfg.indexers,
                &cfg.arr_sync,
                &cfg.indexers_proxy,
                cfg.web.enable_torznab_proxy,
                db.clone(),
                events.clone(),
            )?;
            if let Err(err) = hub.hydrate_from_db().await {
                warn!(error = %err, "failed hydrating indexer telemetry from database");
            }
            hub
        };
        #[cfg(feature = "indexers")]
        registry
            .register_with_policy(
                Arc::new(indexers.clone()),
                cfg.modules.is_enabled(ModuleId::Indexers),
                restart_policy,
            )
            .await;

        #[cfg(any(
            feature = "bt-external",
            feature = "usenet",
            feature = "crossseed",
            feature = "guardian"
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
        let bt_external_backends = {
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
                let qb = Arc::new(QbittorrentBackend::new(qb_cfg)?);
                qbit_backends.push(Arc::clone(&qb));
                ext_backends.push(qb);
            }
            let mut tr_backend: Option<Arc<dyn monarr_core::TransferBackend>> = None;
            if let Some(ref tr_cfg) = cfg.clients.transmission {
                let tr: Arc<dyn monarr_core::TransferBackend> =
                    Arc::new(TransmissionBackend::new(tr_cfg.clone())?);
                tr_backend = Some(Arc::clone(&tr));
                ext_backends.push(tr);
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
                if let Some(tr) = tr_backend {
                    transfers.register_backend(tr).await;
                }
            }
            Arc::new(RwLock::new(ext_backends))
        };

        #[cfg(feature = "usenet")]
        let usenet = {
            let usenet = Arc::new(UsenetEngine::new(cfg.usenet.clone()));
            let enabled = cfg.modules.is_enabled(ModuleId::Usenet);
            registry
                .register_with_policy(
                    Arc::clone(&usenet) as Arc<dyn monarr_core::Module>,
                    enabled,
                    restart_policy,
                )
                .await;
            if enabled {
                transfers
                    .register_backend(Arc::clone(&usenet) as Arc<dyn monarr_core::TransferBackend>)
                    .await;
            }
            usenet
        };

        let hmac_hex = db
            .get_or_init_kv_string("artwork.hmac_secret", || {
                format!(
                    "{}{}",
                    uuid::Uuid::new_v4().simple(),
                    uuid::Uuid::new_v4().simple()
                )
            })
            .await
            .unwrap_or_else(|_| "monarr-ephemeral-artwork-hmac-key".to_string());
        let art_max_mb = cfg
            .media
            .artwork_cache_max_mb
            .max(cfg.plex.artwork_cache_max_mb);
        let artwork_store = Arc::new(monarr_storage::ArtworkStore::new(
            cfg.general.data_dir.join("cache").join("artwork"),
            art_max_mb,
            hmac_hex.as_bytes(),
        )?);

        #[cfg(any(feature = "media-tv", feature = "media-movies"))]
        let media = {
            let m = Arc::new(MediaManager::with_discovery(
                cfg.media.clone(),
                cfg.storage.import_mode,
                cfg.media.discovery_roots.clone(),
                cfg.arr_sync.clone(),
                db.clone(),
                storage.clone(),
                indexers.clone(),
                transfers.clone(),
                events.clone(),
            ));
            m.set_artwork_store(Arc::clone(&artwork_store));
            m.set_mutation_policy(cfg.general.mutation_policy());
            m.set_storage_media_roots(cfg.storage.media_roots.clone());
            m.set_admission(admission.clone());
            m
        };

        #[cfg(feature = "media-tv")]
        registry
            .register_with_policy(
                Arc::new(monarr_media::TvMediaModule::new(Arc::clone(&media))),
                cfg.modules.is_enabled(ModuleId::MediaTv),
                restart_policy,
            )
            .await;

        #[cfg(feature = "media-movies")]
        registry
            .register_with_policy(
                Arc::new(monarr_media::MovieMediaModule::new(Arc::clone(&media))),
                cfg.modules.is_enabled(ModuleId::MediaMovies),
                restart_policy,
            )
            .await;

        let shared_cfg = Arc::new(RwLock::new(cfg.clone()));
        let live_web_cfg = Arc::new(RwLock::new(cfg.web.clone()));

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
                cfg.modules.is_enabled(ModuleId::MediaSubtitles),
                restart_policy,
            )
            .await;

        #[cfg(feature = "guardian")]
        let guardian = {
            let g = GuardianEngine::new(
                cfg.guardian.clone(),
                cfg.storage.download_roots.clone(),
                db.clone(),
                transfers.clone(),
                events.clone(),
            );
            g.set_mutation_policy(cfg.general.mutation_policy());
            if let Err(err) = g.reload_rules_from_db().await {
                warn!(error = %err, "failed loading guardian rules from database at startup");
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
        );
        #[cfg(feature = "guardian")]
        guardian.attach_cleanuperr(cleanuperr_runner.clone());
        #[cfg(feature = "guardian")]
        registry
            .register_with_policy(
                Arc::new(guardian.clone()),
                cfg.modules.is_enabled(ModuleId::Guardian),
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
            );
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
                cfg.modules.is_enabled(ModuleId::CrossSeed),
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
            if let Err(err) = store
                .migrate_toml_networks_if_empty(&cfg.racer.irc_networks)
                .await
            {
                warn!(error = %err, "failed migrating TOML IRC networks to racer_networks table");
            }
            if let Err(err) = eng.reload_from_store().await {
                warn!(error = %err, "failed loading racer filters/actions from RacerStore");
            }
            let sup = Arc::new(monarr_racer::RacerNetworkSupervisor::new_inactive(
                Arc::new(eng.clone()),
            ));
            eng.attach_supervisor(Arc::clone(&sup));
            (eng, store, sup)
        };
        #[cfg(feature = "racer")]
        registry
            .register_with_policy(
                Arc::new(racer.clone()),
                cfg.modules.is_enabled(ModuleId::Racer),
                restart_policy,
            )
            .await;

        #[cfg(feature = "indexers")]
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
            media.set_announce_resolver(Some(resolver));
        }

        #[cfg(feature = "mediaserver")]
        let mediaserver = {
            let mut eng = MediaServerEngine::new(cfg.mediaserver.clone(), db.clone())
                .with_allowed_media_roots(collect_mediaserver_allowed_roots(&cfg));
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
                cfg.modules.is_enabled(ModuleId::MediaServer),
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
                cfg.modules.is_enabled(ModuleId::Plex),
                restart_policy,
            )
            .await;
        #[cfg(all(feature = "plex", any(feature = "media-tv", feature = "media-movies")))]
        if cfg.modules.is_enabled(ModuleId::Plex) {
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
                cfg.modules.is_enabled(ModuleId::MediaFeeds),
                restart_policy,
            )
            .await;

        #[cfg(feature = "transcode")]
        let tdarr = TranscodeEngine::new(cfg.arr.transcode.clone(), db.clone(), events.clone());
        #[cfg(feature = "transcode")]
        registry
            .register_with_policy(
                Arc::new(tdarr.clone()),
                cfg.modules.is_enabled(ModuleId::Transcode),
                restart_policy,
            )
            .await;

        #[cfg(feature = "integrity")]
        let checkrr = IntegrityEngine::new(cfg.arr.integrity.clone(), db.clone(), events.clone());
        #[cfg(feature = "integrity")]
        registry
            .register_with_policy(
                Arc::new(checkrr.clone()),
                cfg.modules.is_enabled(ModuleId::Integrity),
                restart_policy,
            )
            .await;

        #[cfg(feature = "collections")]
        let kometa = {
            let originals_dir = cfg.general.data_dir.join("artwork").join("originals");
            #[allow(unused_mut)]
            let mut k = CollectionsEngine::new(cfg.arr.collections.clone(), db.clone())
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
                    let mut fallback =
                        CollectionsEngine::new(cfg.arr.collections.clone(), db.clone())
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
                cfg.modules.is_enabled(ModuleId::Collections),
                restart_policy,
            )
            .await;

        #[cfg(feature = "policy-sync")]
        let recyclarr =
            PolicySyncEngine::new(cfg.arr.policy_sync.clone(), db.clone(), events.clone())
                .with_http_pool(http_pool.clone());
        #[cfg(feature = "policy-sync")]
        registry
            .register_with_policy(
                Arc::new(recyclarr.clone()),
                cfg.modules.is_enabled(ModuleId::PolicySync),
                restart_policy,
            )
            .await;

        #[cfg(feature = "requests")]
        let auth_service = AuthService::new(db.clone(), vault.clone());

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
                cfg.modules.is_enabled(ModuleId::Requests),
                restart_policy,
            )
            .await;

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
            let defer_flag = Arc::clone(&stream_defer_flag);
            #[cfg(feature = "plex")]
            let defer_plex = plex.clone();
            let lock_cfg = Arc::clone(&shared_cfg);
            eng.with_stream_deferral_check(Arc::new(move || {
                let flagged = defer_flag.load(std::sync::atomic::Ordering::SeqCst);
                #[cfg(feature = "plex")]
                {
                    flagged || defer_plex.should_defer_maintenance().is_some()
                }
                #[cfg(not(feature = "plex"))]
                {
                    flagged
                }
            }))
            .with_mutation_lock_check(Arc::new(move || {
                lock_cfg
                    .try_read()
                    .map(|c| c.general.lock_runtime_mutations)
                    .unwrap_or(true)
            }))
        };
        #[cfg(feature = "retention")]
        registry
            .register_with_policy(
                Arc::new(maintainerr.clone()),
                cfg.modules.is_enabled(ModuleId::Retention),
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
                cfg.modules.is_enabled(ModuleId::Notifications),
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
            engine
        };
        #[cfg(feature = "live-tv")]
        registry
            .register_with_policy(
                Arc::new(livetv.clone()),
                cfg.modules.is_enabled(ModuleId::LiveTv),
                restart_policy,
            )
            .await;

        #[cfg(feature = "horizon")]
        let horizon = Arc::new(HorizonEngine::new(Arc::clone(&shared_cfg), db.clone())?);
        #[cfg(feature = "horizon")]
        registry
            .register_with_policy(
                Arc::clone(&horizon) as Arc<dyn monarr_core::Module>,
                cfg.modules.is_enabled(ModuleId::Horizon),
                restart_policy,
            )
            .await;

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

            racer.set_action_deps(monarr_racer::ActionExecutionDeps {
                resolver: Some(resolver),
                transfer_backend: tb_opt,
                free_space_provider: free_space_opt,
                notification_sink: notif_sink,
                cross_seed_sink: cs_sink,
                secret_provider: Some(secret_provider),
                store: Some(Arc::clone(&racer_store)),
                http: http_pool.clone(),
                events: events.clone(),
            });
        }

        #[cfg(any(
            feature = "mediaserver",
            feature = "media-subtitles",
            feature = "media-feeds",
            feature = "collections"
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
                let sync_eng = monarr_postprocess::SubtitleSyncEngine::new(
                    admission.clone(),
                    memory_budget.clone(),
                    &cfg.arr.subtitles,
                    &cfg.arr.feeds.ffmpeg_bin,
                );
                let sub_handler = monarr_postprocess::SubtitlePostProcessHandler::new(
                    db.clone(),
                    providers,
                    sync_eng,
                    admission.clone(),
                    &cfg.arr.feeds.ffmpeg_bin,
                );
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
                    admission: admission.clone(),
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
            worker
        };

        let irc_bridge_telemetry = Arc::new(std::sync::Mutex::new(IrcBridgeTelemetry::default()));
        let http_client = http_pool.standard().clone();
        let http_client_no_proxy = http_pool.no_proxy().clone();
        let artwork_enrichment_cache = Arc::new(ArtworkEnrichmentCache::new());
        let globe_inputs_cache = Arc::new(GlobeInputsCache::new());
        #[cfg(feature = "media-subtitles")]
        let wanted_subtitles_cache = Arc::new(WantedSubtitlesCache::new());
        let runtime = Arc::new(Self {
            base_config,
            config: shared_cfg,
            live_web_cfg,
            db,
            telemetry_db,
            vault,
            vault_persistent: true,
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
            core_tasks: tokio::sync::Mutex::new(Vec::new()),
            artwork_enrichment_cache,
            globe_inputs_cache,
            #[cfg(feature = "media-subtitles")]
            wanted_subtitles_cache,
            #[cfg(feature = "indexers")]
            indexers,
            #[cfg(feature = "indexers")]
            btn_rpc: Arc::new(RwLock::new(None)),
            #[cfg(any(
                feature = "bt-external",
                feature = "usenet",
                feature = "crossseed",
                feature = "guardian"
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
            #[cfg(any(feature = "media-tv", feature = "media-movies"))]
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
                feature = "collections"
            ))]
            postprocess_worker,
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
            #[cfg(feature = "media-feeds")]
            rss_feeds,
        });

        #[cfg(any(
            feature = "mediaserver",
            feature = "media-subtitles",
            feature = "media-feeds",
            feature = "collections"
        ))]
        {
            let worker = Arc::clone(&runtime.postprocess_worker);
            let worker_cancel = runtime.core_cancel.child_token();
            let h = tokio::spawn(async move {
                if let Err(err) = worker.run(worker_cancel).await {
                    warn!(error = %err, "postprocess worker exited with error");
                }
            });
            core_tasks.push(("postprocess_worker", h));
        }

        #[cfg(feature = "mcp")]
        let mcp_server = McpServer::with_config_and_db(
            Arc::clone(&runtime) as Arc<dyn ControlPlane>,
            cfg.mcp.clone(),
            runtime.db.clone(),
        );
        #[cfg(feature = "mcp")]
        registry
            .register_with_policy(
                Arc::new(mcp_server.clone()),
                cfg.modules.is_enabled(ModuleId::Mcp),
                restart_policy,
            )
            .await;

        #[cfg(all(feature = "live-tv", feature = "plex"))]
        {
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
            #[cfg(not(feature = "mediaserver"))]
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
            .with_livetv_router(livetv_router);
            registry
                .register_with_policy(
                    Arc::new(web_mod),
                    cfg.modules.is_enabled(ModuleId::Web),
                    restart_policy,
                )
                .await;
        }

        runtime.spawn_core_background_tasks(
            &cfg,
            triage_events,
            email_events,
            defer_events,
            stream_defer_flag,
            &mut core_tasks,
        );

        match runtime.load_native_indexers_from_db().await {
            Ok(count) if count > 0 => {
                tracing::info!(count, "vault/db: loaded native indexers from database");
            }
            Ok(_) => {}
            Err(err) => {
                warn!(error = %err, "failed loading native indexers from database at startup");
            }
        }

        match runtime.wire_btn_secret().await {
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

        // Background Swarm Globe snapshot warmer & privacy-preserving flow history collector (zero IPs stored).
        #[cfg(not(test))]
        {
            let cfg_snap = runtime.config.read().await.clone();
            trigger_wan_home_if_needed(&runtime.globe, &cfg_snap);
        }
        runtime.spawn_globe_collector_task(&mut core_tasks);

        runtime.core_tasks.lock().await.extend(core_tasks);

        Ok(runtime)
    }

    /// Reads `btn.api_key` from the encrypted vault (if present) and wires one shared
    /// `BtnJsonRpcClient` (150 calls/hour budget) into the indexer hub, Guardian live sync,
    /// Horizon new-series radar, and CrossSeed pre-2023 hash lookup without mutating `monarr.toml`.
    pub async fn wire_btn_secret(&self) -> Result<bool> {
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
            let btn_cfg = monarr_core::config::IndexerConfig {
                id: "btn-rpc".into(),
                name: "BroadcastheNet (JSON-RPC)".into(),
                kind: monarr_core::config::IndexerKind::BtnJsonRpc,
                url: "https://api.broadcasthe.net/".into(),
                api_key: Some(secret),
                cookie: None,
                enabled: true,
                requests_per_minute: 2,
                burst: 2,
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
            self.indexers.upsert_runtime_indexer(btn_cfg.clone()).await;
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
            #[cfg(not(test))]
            {
                let warm_client = Arc::clone(&client);
                tokio::spawn(async move {
                    let _ = warm_client.fetch_intel_snapshot().await;
                });
            }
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

    /// Loads persisted `native_indexers` rows from SQLite, opens any referenced vault
    /// credential slots strictly in memory, and upserts them into `IndexerHub`.
    pub async fn load_native_indexers_from_db(&self) -> Result<usize> {
        #[cfg(not(feature = "indexers"))]
        {
            Ok(0)
        }
        #[cfg(feature = "indexers")]
        {
            let rows = self.db.list_native_indexers().await?;
            let mut loaded = 0usize;
            for row in rows {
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
            Ok(loaded)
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

    pub(crate) async fn ensure_mutations_allowed(&self, action: &str) -> Result<()> {
        if self.config.read().await.general.lock_runtime_mutations {
            return Err(MonarrError::Policy(format!(
                "runtime mutations are locked in config; '{action}' refused"
            )));
        }
        Ok(())
    }

    pub(super) async fn ensure_mutations_allowed_for_kind(
        &self,
        kind: MediaKind,
        action: &str,
    ) -> Result<()> {
        self.config
            .read()
            .await
            .general
            .mutation_policy()
            .ensure_allowed(kind, action)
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

#[cfg(feature = "mediaserver")]
pub(super) fn collect_mediaserver_allowed_roots(cfg: &MonarrConfig) -> Vec<std::path::PathBuf> {
    let mut roots = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for p in cfg
        .storage
        .media_roots
        .iter()
        .chain(cfg.media.discovery_roots.iter())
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
        SecretVault::load_from_key_file(&plain_path)?
    } else {
        SecretVault::load_or_init_at_path(&hidden_path)?
    };
    Ok((vault, "data_dir"))
}

pub(super) async fn resolve_config_vault_placeholders(
    db: &Database,
    vault: &SecretVault,
    cfg: &mut MonarrConfig,
) {
    for src in &mut cfg.arr_sync {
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
    resolve_opt_secret_placeholder(db, vault, &mut cfg.media.plex_token).await;
    resolve_opt_secret_placeholder(db, vault, &mut cfg.media.tmdb_api_key).await;
    resolve_opt_secret_placeholder(db, vault, &mut cfg.media.tvdb_api_key).await;
    resolve_opt_secret_placeholder(db, vault, &mut cfg.media.opensubtitles_api_key).await;
    resolve_opt_secret_placeholder(db, vault, &mut cfg.plex.token).await;
    resolve_opt_secret_placeholder(db, vault, &mut cfg.web.auth_token).await;
    resolve_opt_secret_placeholder(db, vault, &mut cfg.web.sonarr_compat_api_key).await;
    resolve_opt_secret_placeholder(db, vault, &mut cfg.web.radarr_compat_api_key).await;
    resolve_opt_secret_placeholder(db, vault, &mut cfg.web.seerr_compat_api_key).await;
    resolve_opt_secret_placeholder(db, vault, &mut cfg.web.torznab_api_key).await;
    resolve_opt_secret_placeholder(db, vault, &mut cfg.mcp.auth_token).await;
    for net in &mut cfg.racer.irc_networks {
        resolve_opt_secret_placeholder(db, vault, &mut net.nickserv_password).await;
    }
}
