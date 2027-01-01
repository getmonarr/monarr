#[allow(unused_imports)]
use super::*;

impl MonarrRuntime {
    pub(super) fn spawn_core_background_tasks(
        self: &Arc<Self>,
        cfg: &MonarrConfig,
        #[allow(unused_variables)] serving: bool,
        local_secrets: bool,
        (triage_events, email_events, defer_events): (EventBus, EventBus, EventBus),
        #[allow(unused_variables)] stream_defer_flag: Arc<std::sync::atomic::AtomicBool>,
        core_tasks: &mut Vec<(&'static str, tokio::task::JoinHandle<()>)>,
    ) {
        #[cfg(not(all(
            feature = "plex",
            any(
                feature = "mediaserver",
                feature = "media-subtitles",
                feature = "media-feeds",
                feature = "collections",
                feature = "media-library",
                feature = "retention"
            )
        )))]
        let _ = &defer_events;
        if local_secrets {
            return;
        }
        self.storage.set_allow_cross_mount_torrent_copy(
            cfg.storage.allow_cross_mount_torrent_copy || cfg.media.allow_cross_mount_torrent_copy,
        );
        #[cfg(any(
            feature = "plex",
            all(feature = "bt-external", feature = "media-library")
        ))]
        if serving {
            if let Some(handle) = self.start_verified_labels(&triage_events) {
                core_tasks.push(("verified_labels", handle));
            }
        }
        #[cfg(all(feature = "media-tv", feature = "media-feeds"))]
        if serving {
            core_tasks.push((
                "youtube_tv",
                tokio::spawn(Arc::clone(self).run_youtube_tv()),
            ));
        }
        let runtime = Arc::clone(self);
        let heartbeat_events = triage_events.clone();
        let heartbeat_data_dir = cfg.general.data_dir.clone();
        let triage_handle = crate::auto_triage::spawn_auto_triage_watcher(
            triage_events,
            Arc::clone(&runtime.config),
            Arc::clone(&runtime) as Arc<dyn ControlPlane>,
            runtime.core_cancel.child_token(),
        );
        core_tasks.push(("auto_triage", triage_handle));
        #[cfg(feature = "web")]
        if cfg.web.assistant_native_incidents {
            core_tasks.push((
                "local_incidents",
                tokio::spawn(Arc::clone(self).incident_worker()),
            ));
        }
        let heartbeat_db_path = cfg.resolved_db_path();
        let heartbeat_handle = crate::auto_triage::spawn_burnin_telemetry_heartbeat(
            heartbeat_data_dir,
            heartbeat_db_path,
            heartbeat_events,
            Arc::clone(&runtime) as Arc<dyn ControlPlane>,
            runtime.core_cancel.child_token(),
        );
        core_tasks.push(("burnin_heartbeat", heartbeat_handle));

        // Staggered DB & TelemetryDb maintenance coordinated via unified jittered scheduler.
        {
            let scheduler = monarr_kernel::PeriodicScheduler::new(
                runtime.registry.clone(),
                runtime.admission.clone(),
                runtime.core_cancel.child_token(),
            );
            #[cfg(all(feature = "guardian", feature = "media-library"))]
            if serving {
                let worker = Arc::clone(self);
                let handle = scheduler.spawn_job(
                    monarr_kernel::PeriodicJobSpec {
                        name: "library_storage",
                        module_id: Some(ModuleId::Guardian),
                        cadence: std::time::Duration::from_secs(600),
                        initial_delay: std::time::Duration::from_secs(90),
                        jitter_pct: 10,
                        admission: None,
                        timeout: std::time::Duration::from_secs(900),
                    },
                    move || {
                        let worker = Arc::clone(&worker);
                        async move {
                            if let Err(error) = Box::pin(worker.video_storage_tick()).await {
                                warn!(%error, "library storage pass held");
                            }
                        }
                    },
                );
                core_tasks.push(("library_storage", handle));

                #[cfg(feature = "media-tv")]
                {
                    let worker = Arc::clone(self);
                    let retry = Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new()));
                    let handle = scheduler.spawn_job(
                        monarr_kernel::PeriodicJobSpec {
                            name: "episode_preferences",
                            module_id: Some(ModuleId::Guardian),
                            cadence: std::time::Duration::from_secs(45),
                            initial_delay: std::time::Duration::from_secs(20),
                            jitter_pct: 10,
                            admission: None,
                            timeout: std::time::Duration::from_secs(900),
                        },
                        move || {
                            let worker = Arc::clone(&worker);
                            let retry = Arc::clone(&retry);
                            async move {
                                if let Err(error) =
                                    Box::pin(worker.episode_preference_tick(&retry)).await
                                {
                                    warn!(%error, "episode reference review held");
                                }
                            }
                        },
                    );
                    core_tasks.push(("episode_preferences", handle));
                }

                // Read-only tracker queries can wait for provider capacity.
                // Keep them off the time-sensitive retirement worker.
                #[cfg(feature = "media-tv")]
                {
                    let worker = Arc::clone(self);
                    let handle = scheduler.spawn_job(
                        monarr_kernel::PeriodicJobSpec {
                            name: "library_tracker_discovery",
                            module_id: Some(ModuleId::Guardian),
                            cadence: std::time::Duration::from_secs(60),
                            initial_delay: std::time::Duration::from_secs(30),
                            jitter_pct: 10,
                            admission: None,
                            timeout: std::time::Duration::from_secs(1560),
                        },
                        move || {
                            let worker = Arc::clone(&worker);
                            async move {
                                if Box::pin(worker.discovery_tick()).await.is_err() {
                                    warn!("tracker discovery held");
                                }
                            }
                        },
                    );
                    core_tasks.push(("library_tracker_discovery", handle));
                }

                // This worker only checks already published replacements. It
                // has no search or torrent detach step, even in cleanup-only mode.
                let worker = Arc::clone(self);
                let handle = scheduler.spawn_job(
                    monarr_kernel::PeriodicJobSpec {
                        name: "library_local_cleanup",
                        module_id: Some(ModuleId::Guardian),
                        cadence: std::time::Duration::from_secs(60),
                        initial_delay: std::time::Duration::from_secs(30),
                        jitter_pct: 10,
                        admission: None,
                        timeout: std::time::Duration::from_secs(900),
                    },
                    move || {
                        let worker = Arc::clone(&worker);
                        async move {
                            #[cfg(feature = "media-tv")]
                            if Box::pin(worker.archive_tick()).await.is_err() {
                                warn!("archived original review held");
                            }
                            if let Err(error) = Box::pin(worker.video_local_cleanup_tick()).await {
                                warn!(%error, "replaced local file cleanup held");
                            }
                        }
                    },
                );
                core_tasks.push(("library_local_cleanup", handle));
            }
            #[cfg(all(
                feature = "guardian",
                feature = "media-tv",
                feature = "bt-external",
                feature = "indexers"
            ))]
            if serving {
                let worker = Arc::clone(self);
                let handle = scheduler.spawn_job(
                    monarr_kernel::PeriodicJobSpec {
                        name: "cleanuperr_tv_recovery",
                        module_id: Some(ModuleId::Guardian),
                        cadence: std::time::Duration::from_secs(
                            cfg.guardian.cleanuperr.check_interval_secs.clamp(60, 86400),
                        ),
                        initial_delay: std::time::Duration::from_secs(120),
                        jitter_pct: 10,
                        admission: None,
                        timeout: std::time::Duration::from_secs(600),
                    },
                    move || {
                        let worker = Arc::clone(&worker);
                        async move {
                            if let Err(error) = Box::pin(worker.stall_recovery_tick()).await {
                                warn!(error = %monarr_core::redact_text_secrets(&error.to_string()), "Cleanuperr TV recovery pass held");
                            }
                        }
                    },
                );
                core_tasks.push(("cleanuperr_tv_recovery", handle));
            }
            let maint_db = runtime.db.clone();
            let maint_tel = runtime.telemetry_db.clone();
            let maint_cfg = Arc::clone(&runtime.config);
            let last_watch_prune = Arc::new(std::sync::atomic::AtomicI64::new(0));
            let maint_cadence = if runtime.memory_budget.constrained_256m {
                std::time::Duration::from_secs(4 * 3600)
            } else {
                std::time::Duration::from_secs(6 * 3600)
            };
            let maint_handle = scheduler.spawn_job(
                monarr_kernel::PeriodicJobSpec {
                    name: "db_telemetry_maintenance",
                    module_id: None,
                    cadence: maint_cadence,
                    initial_delay: std::time::Duration::from_secs(30),
                    jitter_pct: 10,
                    admission: Some(monarr_kernel::AdmissionKind::DbMaintenance),
                    timeout: std::time::Duration::from_secs(120),
                },
                move || {
                    let maint_db = maint_db.clone();
                    let maint_tel = maint_tel.clone();
                    let maint_cfg = Arc::clone(&maint_cfg);
                    let last_watch_prune = Arc::clone(&last_watch_prune);
                    async move {
                        let _ = maint_tel.flush().await;
                        let retain_days = maint_cfg
                            .read()
                            .await
                            .globe
                            .history_hourly_retention_days
                            .max(1) as i64;
                        if let Err(err) = maint_tel.prune_older_than(retain_days).await {
                            warn!(error = %err, "periodic telemetry_db prune failed");
                        }
                        let now = chrono::Utc::now();
                        let last_ts = last_watch_prune.load(std::sync::atomic::Ordering::Relaxed);
                        if last_ts == 0 || (now.timestamp() - last_ts) >= 24 * 3600 {
                            let (watch_retain_days, job_retain_days) = {
                                let c = maint_cfg.read().await;
                                (
                                    u64::from(c.arr.telemetry.retain_days.max(1)),
                                    u64::from(c.arr.postprocess.job_retention_days.max(1)),
                                )
                            };
                            let cutoff = monarr_core::utc_days_ago(now, watch_retain_days);
                            match maint_db.prune_watch_events_older_than(cutoff).await {
                                Ok(_) => {
                                    last_watch_prune.store(
                                        now.timestamp(),
                                        std::sync::atomic::Ordering::Relaxed,
                                    );
                                }
                                Err(err) => {
                                    warn!(error = %err, "periodic watch_events prune failed");
                                }
                            }
                            let job_cutoff =
                                monarr_core::utc_days_ago(now, job_retain_days).to_rfc3339();
                            if let Err(err) = maint_db
                                .with_conn_background(move |conn| {
                                    conn.execute(
                                        "DELETE FROM postprocess_jobs
                                         WHERE status IN ('succeeded', 'dead_letter', 'cancelled')
                                           AND julianday(updated_at) < julianday(?1)",
                                        monarr_db::rusqlite::params![&job_cutoff],
                                    )
                                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                                    Ok(())
                                })
                                .await
                            {
                                warn!(error = %err, "periodic postprocess_jobs prune failed");
                            }
                        }
                        if let Err(err) = maint_db
                            .with_conn_background(|c| {
                                c.execute_batch("PRAGMA wal_checkpoint(PASSIVE);")
                                    .map_err(|e| MonarrError::Database(e.to_string()))
                            })
                            .await
                        {
                            warn!(error = %err, "periodic passive WAL checkpoint failed");
                        }
                    }
                },
            );
            core_tasks.push(("db_telemetry_maintenance", maint_handle));

            #[cfg(feature = "requests")]
            {
                let auth_prune = runtime.auth_service.clone();
                let auth_handle = scheduler.spawn_job(
                    monarr_kernel::PeriodicJobSpec {
                        name: "auth_session_prune",
                        module_id: None,
                        cadence: std::time::Duration::from_secs(3600),
                        initial_delay: std::time::Duration::from_secs(60),
                        jitter_pct: 10,
                        admission: Some(monarr_kernel::AdmissionKind::DbMaintenance),
                        timeout: std::time::Duration::from_secs(60),
                    },
                    move || {
                        let auth_prune = auth_prune.clone();
                        async move {
                            match auth_prune.prune_expired_sessions().await {
                                Ok(pruned) if pruned > 0 => {
                                    tracing::info!(pruned, "pruned expired auth sessions");
                                }
                                Ok(_) => {}
                                Err(err) => {
                                    warn!(error = %err, "periodic auth session prune failed");
                                }
                            }
                        }
                    },
                );
                core_tasks.push(("auth_session_prune", auth_handle));
            }
        }

        // Background email notifier + IRC two-way bridge outbound notifier & AGY summarizer.
        let email_cfg_handle = Arc::clone(&runtime.config);
        let email_db = runtime.db.clone();
        let email_cancel = runtime.core_cancel.child_token();
        #[cfg(feature = "notifications")]
        let email_registry = runtime.registry.clone();
        let email_handle = tokio::spawn(async move {
            let mut rx = email_events.subscribe();
            let mut alert_gate = EmailAlertGate::load_from_db(&email_db).await;
            let import_wake = tokio::sync::Notify::new();
            let fallback_imports = async {
                let mut idle_step = 0u32;
                let mut jitter_seq = 0u64;
                loop {
                    #[cfg(feature = "notifications")]
                    if email_registry.is_enabled_sync(ModuleId::Notifications) {
                        jitter_seq = jitter_seq.wrapping_add(1);
                        if wait_import_wake_or_delay(&import_wake, idle_step, jitter_seq).await {
                            idle_step = 0;
                        } else {
                            idle_step = idle_step.saturating_add(1).min(4);
                        }
                        continue;
                    }
                    let Ok(ids) = email_db.due_import_effects().await else {
                        warn!("could not load pending import emails");
                        jitter_seq = jitter_seq.wrapping_add(1);
                        if wait_import_wake_or_delay(&import_wake, idle_step, jitter_seq).await {
                            idle_step = 0;
                        } else {
                            idle_step = idle_step.saturating_add(1).min(4);
                        }
                        continue;
                    };
                    if ids.len() == 16 {
                        import_wake.notify_one();
                    }
                    let mut had_defer_err = false;
                    for id in &ids {
                        #[cfg(feature = "notifications")]
                        if email_registry.is_enabled_sync(ModuleId::Notifications) {
                            break;
                        }
                        let email = email_cfg_handle.read().await.email.clone();
                        if send_import_email(&email_db, id, &email).await.is_err() {
                            warn!("import email deferred or awaiting confirmation");
                            if email_db.defer_import_effect(id).await.is_err() {
                                had_defer_err = true;
                                break;
                            }
                        }
                    }
                    let _ = email_db.reconcilable_import_effects().await;
                    if ids.is_empty() || had_defer_err {
                        jitter_seq = jitter_seq.wrapping_add(1);
                        if wait_import_wake_or_delay(&import_wake, idle_step, jitter_seq).await {
                            idle_step = 0;
                        } else {
                            idle_step = idle_step.saturating_add(1).min(4);
                        }
                    } else {
                        idle_step = 0;
                    }
                }
            };
            tokio::pin!(fallback_imports);
            // An alert task returns its event and whether the email was sent.
            let mut in_flight_emails =
                tokio::task::JoinSet::<Option<(monarr_core::MonarrEvent, bool)>>::new();
            loop {
                tokio::select! {
                    _ = email_cancel.cancelled() => break,
                    Some(done) = in_flight_emails.join_next(), if !in_flight_emails.is_empty() => {
                        if let Ok(Some((ev, sent))) = done {
                            alert_gate.finish_send(&email_db, &ev, sent, chrono::Utc::now()).await;
                        }
                    }
                    _ = &mut fallback_imports => break,
                    recv = rx.recv() => {
                        match recv {
                            Ok(monarr_core::MonarrEvent::FileImported { media_file_id: Some(_), .. }) => {
                                import_wake.notify_one();
                            }
                            Ok(monarr_core::MonarrEvent::IrcMentioned {
                                network,
                                channel,
                                sender,
                                is_direct_message,
                                message,
                                context_lines,
                                at,
                            }) => {
                                let cfg_snapshot = email_cfg_handle.read().await.clone();
                                let bcfg = cfg_snapshot.racer.irc_bridge.clone();
                                if bcfg.enabled {
                                    let recipients = if !bcfg.notify_to.is_empty() {
                                        bcfg.notify_to.clone()
                                    } else {
                                        cfg_snapshot.email.notify_to.clone()
                                    };
                                    let from_opt = bcfg
                                        .bridge_address
                                        .as_deref()
                                        .or(bcfg.username.as_deref())
                                        .map(str::trim)
                                        .filter(|s| !s.is_empty())
                                        .map(ToOwned::to_owned);
                                    let pass_opt = bcfg
                                        .password
                                        .as_ref()
                                        .map(|s| s.expose_secret().to_string())
                                        .filter(|s| !s.is_empty());
                                    let smtp_opt = bcfg
                                        .smtp_host
                                        .as_deref()
                                        .map(str::trim)
                                        .filter(|s| !s.is_empty())
                                        .map(ToOwned::to_owned);

                                    if let (Some(from_addr), Some(password), Some(smtp_host)) =
                                        (from_opt, pass_opt, smtp_opt)
                                    {
                                        if !recipients.is_empty() {
                                            let db_clone = email_db.clone();
                                            in_flight_emails.spawn(async move {
                                                let thread_id: String =
                                                    uuid::Uuid::new_v4().simple().to_string()[..8]
                                                        .to_string();
                                                let target = if is_direct_message {
                                                    sender.clone()
                                                } else {
                                                    channel.clone()
                                                };
                                                let _ = crate::email::save_irc_bridge_thread(
                                                    &db_clone,
                                                    crate::email::IrcBridgeThread {
                                                        thread_id: thread_id.clone(),
                                                        network: network.clone(),
                                                        target,
                                                        is_dm: is_direct_message,
                                                        original_sender: sender.clone(),
                                                        created_at: at.to_rfc3339(),
                                                    },
                                                )
                                                .await;

                                                let keep_n = bcfg.context_lines.clamp(5, 50);
                                                let slice_start =
                                                    context_lines.len().saturating_sub(keep_n);
                                                let tail_ctx = &context_lines[slice_start..];

                                                let rendered =
                                                    crate::email_template::render_irc_bridge_email(
                                                        &network,
                                                        &channel,
                                                        &sender,
                                                        is_direct_message,
                                                        &message,
                                                        tail_ctx,
                                                        None,
                                                        &thread_id,
                                                    );
                                                let domain = from_addr
                                                    .split_once('@')
                                                    .map(|(_, d)| d)
                                                    .unwrap_or("localhost");
                                                let msg_id = format!("<irc-{thread_id}@{domain}>");
                                                let username = bcfg
                                                    .username
                                                    .as_deref()
                                                    .unwrap_or(&from_addr);
                                                if let Err(err) =
                                                    crate::email::send_smtp_email_custom_html(
                                                        &smtp_host,
                                                        bcfg.smtp_port,
                                                        bcfg.smtp_tls,
                                                        bcfg.display_name.as_deref(),
                                                        &from_addr,
                                                        username,
                                                        &password,
                                                        &recipients,
                                                        &rendered.subject,
                                                        &rendered.text,
                                                        Some(&rendered.html),
                                                        Some(&from_addr),
                                                        Some(&msg_id),
                                                    )
                                                    .await
                                                {
                                                    warn!(error = %err, subject = %rendered.subject, "failed to send IRC bridge notification email");
                                                }
                                                None
                                            });
                                            continue;
                                        }
                                    }
                                }

                                // Avoid duplicate SMTP send when NotificationsEngine is enabled as sole alert dispatcher.
                                #[cfg(feature = "notifications")]
                                if email_registry.is_enabled_sync(ModuleId::Notifications) {
                                    continue;
                                }

                                // Fallback to general email notifier if dedicated IRC bridge is disabled
                                let email_cfg = cfg_snapshot.email;
                                if !email_cfg.enabled || !email_cfg.notify_on_events || email_cfg.notify_to.is_empty() {
                                    continue;
                                }
                                let ev = monarr_core::MonarrEvent::IrcMentioned {
                                    network,
                                    channel,
                                    sender,
                                    is_direct_message,
                                    message,
                                    context_lines,
                                    at,
                                };
                                let Some(rendered) = crate::email_template::render_event_notification(&ev, None) else {
                                    continue;
                                };
                                in_flight_emails.spawn(async move {
                                    if let Err(err) = crate::email::send_smtp_email_html(
                                        &email_cfg,
                                        None,
                                        &rendered.subject,
                                        &rendered.text,
                                        Some(&rendered.html),
                                    )
                                    .await
                                    {
                                        warn!(error = %err, subject = %rendered.subject, "failed to send event notification email");
                                    }
                                    None
                                });
                            }
                            Ok(ev) => {
                                if !matches!(
                                    ev,
                                    monarr_core::MonarrEvent::FileImported { .. }
                                        | monarr_core::MonarrEvent::IndexerHealthChanged { .. }
                                        | monarr_core::MonarrEvent::ReleaseBlocklisted { .. }
                                        | monarr_core::MonarrEvent::GuardianAction {
                                            dry_run: false,
                                            ..
                                        }
                                        | monarr_core::MonarrEvent::IrcMentioned { .. }
                                ) {
                                    continue;
                                }
                                let cfg_snap = email_cfg_handle.read().await.clone();
                                #[cfg(feature = "notifications")]
                                if email_registry.is_enabled_sync(ModuleId::Notifications) {
                                    continue;
                                }
                                let email_cfg = cfg_snap.email;
                                if !email_cfg.enabled || !email_cfg.notify_on_events || email_cfg.notify_to.is_empty() {
                                    if let monarr_core::MonarrEvent::IndexerHealthChanged {
                                        ref indexer_id,
                                        healthy: true,
                                        ..
                                    } = ev
                                    {
                                        alert_gate.mark_indexer_recovered(indexer_id);
                                    }
                                    continue;
                                }
                                let now = chrono::Utc::now();
                                if !alert_gate.should_send(&ev, now) {
                                    continue;
                                }
                                let db_clone = email_db.clone();
                                in_flight_emails.spawn(async move {
                                    let ctx = load_email_event_context(&db_clone, &ev).await;
                                    let Some(rendered) = crate::email_template::render_event_notification(
                                        &ev,
                                        ctx.as_ref(),
                                    ) else {
                                        return Some((ev, true));
                                    };
                                    let sent = crate::email::send_smtp_email_html(
                                        &email_cfg,
                                        None,
                                        &rendered.subject,
                                        &rendered.text,
                                        Some(&rendered.html),
                                    )
                                    .await;
                                    if let Err(err) = &sent {
                                        warn!(error = %err, subject = %rendered.subject, "failed to send event notification email");
                                    }
                                    Some((ev, sent.is_ok()))
                                });
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                                import_wake.notify_one();
                                warn!(skipped, "email notification event subscriber lagged");
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                        }
                    }
                }
            }
            let drain_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
            while !in_flight_emails.is_empty() {
                match tokio::time::timeout_at(drain_deadline, in_flight_emails.join_next()).await {
                    Ok(Some(Ok(Some((ev, sent))))) => {
                        alert_gate
                            .finish_send(&email_db, &ev, sent, chrono::Utc::now())
                            .await;
                    }
                    Ok(_) => {}
                    Err(_) => {
                        in_flight_emails.abort_all();
                        break;
                    }
                }
            }
        });
        core_tasks.push(("email_notifier", email_handle));

        // Attach IMAP reply poller for irc@ email-to-IRC bridge to RacerEngine so it runs
        // strictly within ModuleId::Racer's supervised lifecycle.
        #[cfg(feature = "racer")]
        {
            let poll_cfg = Arc::clone(&runtime.config);
            let poll_db = runtime.db.clone();
            let poll_racer = runtime.racer.callback_handle();
            let poll_tel = Arc::clone(&runtime.irc_bridge_telemetry);
            // Outlives racer restarts, so a relayed reply is never relayed again.
            let poll_inbox =
                Arc::new(tokio::sync::Mutex::new(crate::email::BridgeInbox::default()));
            runtime
                .racer
                .attach_extra_task(Arc::new(move |bridge_cancel| {
                    let poll_cfg = Arc::clone(&poll_cfg);
                    let poll_db = poll_db.clone();
                    let poll_racer = poll_racer.clone();
                    let poll_tel = Arc::clone(&poll_tel);
                    let poll_inbox = Arc::clone(&poll_inbox);
                    Box::pin(async move {
                        let mut failures = 0_u32;
                        loop {
                            if bridge_cancel.is_cancelled() {
                                break;
                            }
                            let bcfg = poll_cfg.read().await.racer.irc_bridge.clone();
                            let mut sleep_secs = if bcfg.enabled {
                                bcfg.poll_interval_secs.max(10)
                            } else {
                                failures = 0;
                                30
                            };

                            if bcfg.enabled {
                                let poll_ts = chrono::Utc::now().to_rfc3339();
                                let mut inbox = poll_inbox.lock().await;
                                let polled = crate::email::relay_unseen_imap_messages(
                                    &bcfg,
                                    &poll_db,
                                    &mut inbox,
                                    |msg| {
                                        relay_bridge_reply(
                                            msg,
                                            &bcfg,
                                            &poll_db,
                                            &poll_racer,
                                            &poll_tel,
                                        )
                                    },
                                )
                                .await;
                                drop(inbox);
                                match polled {
                                    Ok(relay_error) => {
                                        failures = 0;
                                        let mut guard =
                                            poll_tel.lock().unwrap_or_else(|e| e.into_inner());
                                        guard.last_poll_at = Some(poll_ts);
                                        guard.last_error = relay_error;
                                    }
                                    Err(err) => {
                                        // Avoid hammering an unavailable or locked mailbox.
                                        // Respect slower configured intervals and retain every failure.
                                        failures = (failures + 1).min(5);
                                        sleep_secs = sleep_secs
                                            .saturating_mul(1 << failures)
                                            .min(sleep_secs.max(300));
                                        let mut guard =
                                            poll_tel.lock().unwrap_or_else(|e| e.into_inner());
                                        guard.last_poll_at = Some(poll_ts);
                                        guard.last_error = Some(err.to_string());
                                        warn!(error = %err, retry_secs = sleep_secs, "IRC email bridge IMAP poll failed");
                                    }
                                }
                            }

                            tokio::select! {
                                _ = bridge_cancel.cancelled() => break,
                                _ = tokio::time::sleep(std::time::Duration::from_secs(sleep_secs)) => {}
                            }
                        }
                    })
                }));
        }

        #[cfg(feature = "media-library")]
        runtime
            .media
            .set_stream_deferral_flag(Arc::clone(&stream_defer_flag));

        #[cfg(all(
            feature = "plex",
            any(
                feature = "mediaserver",
                feature = "media-subtitles",
                feature = "media-feeds",
                feature = "collections",
                feature = "media-library",
                feature = "retention"
            )
        ))]
        {
            let stream_flag = Arc::clone(&stream_defer_flag);
            let rx = defer_events.subscribe();
            let d_cfg = Arc::clone(&runtime.config);
            let d_plex = runtime.plex.clone();
            let defer_cancel = runtime.core_cancel.child_token();
            let defer_handle = tokio::spawn(track_stream_deferral(
                stream_flag,
                rx,
                d_cfg,
                d_plex,
                STREAM_DEFERRAL_REFRESH,
                defer_cancel,
            ));
            core_tasks.push(("stream_deferral", defer_handle));
        }

        #[cfg(all(unix, feature = "archive", feature = "media-library"))]
        if serving && cfg.media.archive_watch_dir.is_some() {
            let watch_runtime = Arc::clone(self);
            let watch_cancel = runtime.core_cancel.child_token();
            let watch_handle = tokio::spawn(async move {
                if let Err(err) = watch_runtime
                    .enforce_production_writer_fence("archive_watch_inbox", None)
                    .await
                {
                    warn!(error = %err, "archive_watch_inbox blocked by production writer fence");
                    return;
                }
                tokio::select! {
                    biased;
                    _ = watch_cancel.cancelled() => {}
                    _ = crate::runtime::bootstrap::torrent_archive::watch::run(watch_runtime) => {}
                }
            });
            core_tasks.push(("archive_watch_inbox", watch_handle));
        }
        #[cfg(all(not(all(unix, feature = "archive")), feature = "media-library"))]
        if serving && cfg.media.archive_watch_dir.is_some() {
            warn!(
                reason = crate::runtime::missing_archive_capability_reason(),
                "media.archive_watch_dir is configured, but archive_watch_inbox cannot start without native monarr-archive capability"
            );
        }
    }

    #[allow(clippy::ptr_arg)]
    pub(super) fn spawn_globe_collector_task(
        self: &Arc<Self>,
        local_secrets: bool,
        #[allow(unused_variables)] core_tasks: &mut Vec<(
            &'static str,
            tokio::task::JoinHandle<()>,
        )>,
    ) {
        if local_secrets {
            return;
        }
        #[allow(unused_variables)]
        let runtime = self;
        #[cfg(any(
            feature = "bt-external",
            feature = "usenet",
            feature = "crossseed",
            feature = "guardian"
        ))]
        {
            let g_cfg = Arc::clone(&runtime.config);
            let g_tel_db = runtime.telemetry_db.clone();
            let g_svc = Arc::clone(&runtime.globe);
            let g_transfers = runtime.transfers.clone();
            let g_cache = Arc::clone(&runtime.globe_inputs_cache);
            let globe_cancel = runtime.core_cancel.child_token();
            let globe_handle = tokio::spawn(async move {
                let mut ticks = 0u64;
                loop {
                    let (globe_enabled, history_enabled, tick_ms, flush_secs, retain_days) = {
                        let c = g_cfg.read().await;
                        (
                            c.globe.enabled,
                            c.globe.history_enabled,
                            c.globe.clamped_tick_ms(),
                            c.globe.history_flush_secs.clamp(15, 600),
                            c.globe.history_hourly_retention_days.max(1),
                        )
                    };
                    if !(globe_enabled && history_enabled) {
                        g_svc.forget_history_totals();
                    }
                    let active_viewers = active_globe_ws_viewers(&g_cache, tick_ms);
                    if globe_collector_should_poll(globe_enabled, history_enabled, active_viewers) {
                        tokio::select! {
                            biased;
                            _ = globe_cancel.cancelled() => break,
                            _ = async {
                                let _guard = g_cache.refresh_lock.lock().await;
                                if let GlobeInputsLookup::Fresh(cached_batches, _) = g_cache.lookup()
                                {
                                    if history_enabled {
                                        g_svc.flush_history_tick_to_telemetry(
                                            &cached_batches,
                                            &g_tel_db,
                                        );
                                    }
                                    return;
                                }
                                let expected_gen = g_cache.current_gen();
                                let (batches_res, clients) = tokio::join!(
                                    g_transfers.list_all_peers(),
                                    g_transfers.client_versions(),
                                );
                                if let Ok(batches) = batches_res {
                                    g_cache.store_if_gen(expected_gen, batches.clone(), clients);
                                    if history_enabled {
                                        g_svc.flush_history_tick_to_telemetry(&batches, &g_tel_db);
                                    }
                                }
                            } => {}
                        }
                        if history_enabled {
                            ticks = ticks.wrapping_add(1);
                            if ticks.is_multiple_of(60) {
                                if let Err(e) = g_tel_db.prune_older_than(retain_days as i64).await
                                {
                                    warn!(error = %e, "telemetry_db globe hourly prune failed");
                                }
                            }
                        }
                    }
                    let sleep_secs = if history_enabled {
                        flush_secs
                    } else {
                        flush_secs.min(60)
                    };
                    tokio::select! {
                        _ = globe_cancel.cancelled() => break,
                        _ = tokio::time::sleep(std::time::Duration::from_secs(sleep_secs)) => {}
                    }
                }
            });
            core_tasks.push(("globe_collector", globe_handle));
        }
    }
}

#[cfg(any(
    test,
    feature = "bt-external",
    feature = "usenet",
    feature = "crossseed",
    feature = "guardian"
))]
fn active_globe_ws_viewers(cache: &GlobeInputsCache, clamped_tick_ms: u64) -> usize {
    // Connected `/ws/globe` viewers poll snapshots every `tick_ms` (`250..=5000ms`),
    // refreshing `GlobeInputsCache` every 3s (`GLOBE_INPUTS_FRESH_TTL`). A bounded
    // `2 * tick_ms + 3_000ms` window (<= 13s, strictly shorter than the >= 15s collector
    // cadence) detects active viewers without ever keeping an idle collector awake.
    let active_window =
        std::time::Duration::from_millis(clamped_tick_ms.saturating_mul(2).saturating_add(3_000));
    let guard = cache.state.lock().unwrap_or_else(|e| e.into_inner());
    usize::from(
        guard
            .1
            .as_ref()
            .is_some_and(|snap| snap.fetched_at.elapsed() <= active_window),
    )
}

#[cfg(any(
    test,
    feature = "bt-external",
    feature = "usenet",
    feature = "crossseed",
    feature = "guardian"
))]
fn globe_collector_should_poll(
    globe_enabled: bool,
    history_enabled: bool,
    active_ws_viewers: usize,
) -> bool {
    globe_enabled && (history_enabled || active_ws_viewers > 0)
}

fn smtp_recipient_key(addr: &str) -> String {
    let normalized = addr.trim().to_ascii_lowercase();
    let digest = ring::digest::digest(&ring::digest::SHA256, normalized.as_bytes());
    format!("smtp:{}", hex::encode(digest.as_ref()))
}

fn smtp_policy_digest(email: &monarr_core::config::EmailConfig, recipients: &[String]) -> [u8; 32] {
    let mut sorted: Vec<String> = recipients
        .iter()
        .map(|s| s.trim().to_ascii_lowercase())
        .collect();
    sorted.sort();
    sorted.dedup();
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    ctx.update(b"monarr:smtp:import:v1:");
    for part in [
        email.smtp_host.as_deref().unwrap_or(""),
        email.address.as_deref().unwrap_or(""),
    ] {
        ctx.update(&(part.len() as u64).to_be_bytes());
        ctx.update(part.as_bytes());
    }
    ctx.update(&email.smtp_port.to_be_bytes());
    for r in sorted {
        ctx.update(&(r.len() as u64).to_be_bytes());
        ctx.update(r.as_bytes());
    }
    let out = ctx.finish();
    let mut arr = [0u8; 32];
    arr.copy_from_slice(out.as_ref());
    arr
}

async fn send_import_email(
    db: &Database,
    id: &str,
    email: &monarr_core::config::EmailConfig,
) -> Result<()> {
    if !email.enabled || !email.notify_on_events || email.notify_to.is_empty() {
        db.finish_import_effect(id, "suppressed", Some("email_disabled"))
            .await?;
        return Ok(());
    }
    let Some(event) = db.load_import_event(id).await? else {
        db.finish_import_effect(id, "held", Some("owner_changed"))
            .await?;
        return Ok(());
    };
    let ctx = load_email_event_context(db, &event).await;
    let Some(rendered) = crate::email_template::render_event_notification(&event, ctx.as_ref())
    else {
        db.finish_import_effect(id, "held", Some("unsupported"))
            .await?;
        return Ok(());
    };
    let mut recipients: Vec<(String, String)> = Vec::new();
    let mut seen_keys = std::collections::HashSet::new();
    for raw in &email.notify_to {
        let addr = raw.trim().to_string();
        if addr.is_empty() {
            continue;
        }
        let rkey = smtp_recipient_key(&addr);
        if seen_keys.insert(rkey.clone()) {
            recipients.push((rkey, addr));
        }
    }
    if recipients.is_empty() {
        db.finish_import_effect(id, "suppressed", Some("email_disabled"))
            .await?;
        return Ok(());
    }
    let rkeys: Vec<String> = recipients.iter().map(|(k, _)| k.clone()).collect();
    let addrs: Vec<String> = recipients.iter().map(|(_, a)| a.clone()).collect();
    let policy_digest = smtp_policy_digest(email, &addrs);
    let Some(due_keys) = db
        .claim_import_email_with_recipients(id, policy_digest, &rkeys)
        .await?
    else {
        db.finish_import_effect(id, "held", Some("policy_changed"))
            .await?;
        return Ok(());
    };
    if due_keys.is_empty() {
        return Ok(());
    }
    let due_set: std::collections::HashSet<String> = due_keys.into_iter().collect();
    let mut first_err: Option<MonarrError> = None;
    for (rkey, addr) in recipients {
        if !due_set.contains(&rkey) {
            continue;
        }
        let delivery_id = format!("smtp:{id}:{rkey}");
        match crate::email::send_smtp_email_html(
            email,
            Some(vec![addr]),
            &rendered.subject,
            &rendered.text,
            Some(&rendered.html),
        )
        .await
        {
            Ok(_) => {
                db.record_import_recipient_outcome(id, &rkey, "sent", Some(&delivery_id), None)
                    .await?;
            }
            Err(err) => {
                db.record_import_recipient_outcome(
                    id,
                    &rkey,
                    "uncertain",
                    Some(&delivery_id),
                    Some("smtp_unconfirmed"),
                )
                .await?;
                if first_err.is_none() {
                    first_err = Some(err);
                }
            }
        }
    }
    if let Some(err) = first_err {
        return Err(err);
    }
    Ok(())
}

#[cfg(all(
    feature = "plex",
    any(
        feature = "mediaserver",
        feature = "media-subtitles",
        feature = "media-feeds",
        feature = "collections",
        feature = "media-library",
        feature = "retention"
    )
))]
const STREAM_DEFERRAL_REFRESH: std::time::Duration = std::time::Duration::from_secs(30);
const FALLBACK_IMPORT_BASE_SECS: u64 = 5;
const FALLBACK_IMPORT_MAX_SECS: u64 = 60;

fn fallback_import_poll_delay(idle_step: u32, jitter_seq: u64) -> std::time::Duration {
    let shift = idle_step.min(4);
    let base_secs = FALLBACK_IMPORT_BASE_SECS
        .saturating_mul(1u64 << shift)
        .min(FALLBACK_IMPORT_MAX_SECS);
    let jitter_max_ms = (base_secs * 1000) / 5; // up to +20% deterministic jitter
    let jitter_ms = if jitter_max_ms == 0 {
        0
    } else {
        jitter_seq
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(u64::from(idle_step))
            % (jitter_max_ms + 1)
    };
    std::time::Duration::from_millis(base_secs * 1000 + jitter_ms)
}

async fn wait_import_wake_or_delay(
    import_wake: &tokio::sync::Notify,
    idle_step: u32,
    jitter_seq: u64,
) -> bool {
    let delay = fallback_import_poll_delay(idle_step, jitter_seq);
    tokio::select! {
        _ = import_wake.notified() => true,
        _ = tokio::time::sleep(delay) => false,
    }
}

/// Keep the shared "Plex is streaming" flag current. Plex sends no event when it becomes
/// unreachable, so the engine's own view, which expires, is also read every `refresh`.
#[cfg(all(
    feature = "plex",
    any(
        feature = "mediaserver",
        feature = "media-subtitles",
        feature = "media-feeds",
        feature = "collections",
        feature = "media-library",
        feature = "retention"
    )
))]
async fn track_stream_deferral(
    flag: Arc<std::sync::atomic::AtomicBool>,
    mut events: tokio::sync::broadcast::Receiver<monarr_core::MonarrEvent>,
    config: Arc<tokio::sync::RwLock<MonarrConfig>>,
    plex: monarr_plex::PlexEngine,
    refresh: std::time::Duration,
    cancel: tokio_util::sync::CancellationToken,
) {
    use tokio::sync::broadcast::error::RecvError;

    let mut tick = tokio::time::interval(refresh);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        let streaming = tokio::select! {
            _ = cancel.cancelled() => break,
            _ = tick.tick() => plex.should_defer_maintenance().is_some(),
            event = events.recv() => match event {
                Ok(monarr_core::MonarrEvent::PlexSessionUpdated { active_count, .. }) => {
                    active_count > 0
                        && config
                            .read()
                            .await
                            .effective_plex_config()
                            .defer_maintenance_during_streams
                }
                Ok(_) => continue,
                Err(RecvError::Lagged(skipped)) => {
                    warn!(skipped, "stream_deferral event receiver lagged; resyncing stream state");
                    plex.should_defer_maintenance().is_some()
                }
                Err(RecvError::Closed) => break,
            },
        };
        flag.store(streaming, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Check one inbound bridge email and send its text to the IRC thread it answers.
#[cfg(feature = "racer")]
async fn relay_bridge_reply(
    msg: crate::email::InboundBridgeEmail,
    bcfg: &monarr_core::config::IrcEmailBridgeConfig,
    db: &Database,
    racer: &monarr_racer::RacerEngine,
    telemetry: &std::sync::Mutex<IrcBridgeTelemetry>,
) -> crate::email::BridgeReply {
    use crate::email::BridgeReply;

    let telemetry = || telemetry.lock().unwrap_or_else(|e| e.into_inner());
    let allowed = if bcfg.allowed_reply_senders.is_empty() {
        &bcfg.notify_to
    } else {
        &bcfg.allowed_reply_senders
    };
    let sender_email = msg
        .from
        .as_deref()
        .and_then(crate::email::extract_bare_email);
    let sender_ok = sender_email
        .as_deref()
        .is_some_and(|e| allowed.iter().any(|a| a.trim().eq_ignore_ascii_case(e)));
    let auth_ok = crate::email::verify_inbound_bridge_email_auth(
        &msg,
        sender_email.as_deref(),
        bcfg.trusted_authserv_id.as_deref(),
        bcfg.require_dkim_or_spf_pass,
    );
    if !sender_ok || !auth_ok {
        telemetry().replies_rejected += 1;
        warn!(
            uid = msg.uid,
            sender_ok,
            auth_ok,
            "rejected inbound IRC bridge email (unauthorized sender or missing DKIM/SPF)"
        );
        return BridgeReply::Done;
    }
    if let Some(reason) = crate::email::is_automated_or_bounce_email(&msg) {
        telemetry().replies_rejected += 1;
        warn!(
            uid = msg.uid,
            reason, "rejected automated/vacation/bounce IRC bridge email"
        );
        return BridgeReply::Done;
    }
    let Some(tid) = crate::email::extract_thread_id(
        msg.in_reply_to.as_deref(),
        msg.references.as_deref(),
        &msg.subject,
    ) else {
        telemetry().replies_rejected += 1;
        warn!(
            uid = msg.uid,
            "rejected inbound IRC bridge email without valid thread ID"
        );
        return BridgeReply::Done;
    };
    let thread = match crate::email::lookup_irc_bridge_thread(db, &tid).await {
        Ok(Some(thread)) => thread,
        Ok(None) => {
            telemetry().replies_rejected += 1;
            warn!(uid = msg.uid, thread_id = %tid, "unknown IRC bridge thread ID");
            return BridgeReply::Done;
        }
        Err(err) => {
            warn!(error = %err, uid = msg.uid, thread_id = %tid, "could not look up IRC bridge thread");
            return BridgeReply::Retry(err.to_string());
        }
    };
    let reply_lines = crate::email::extract_clean_email_reply(&msg.text_body, bcfg.max_reply_lines);
    if reply_lines.is_empty() {
        return BridgeReply::Done;
    }

    let proof = monarr_racer::EmailBridgeReplyProof {
        email_uid: msg.uid,
        thread_id: tid.clone(),
        sender_email: sender_email.unwrap_or_default(),
    };
    match racer.send_irc_reply(
        &thread.network,
        &thread.target,
        reply_lines,
        &bcfg.blocked_outbound_channels,
        proof,
    ) {
        Ok(_) => {
            let mut guard = telemetry();
            guard.replies_relayed += 1;
            guard.last_reply_at = Some(chrono::Utc::now().to_rfc3339());
            BridgeReply::Done
        }
        Err(err) => {
            let retryable = bridge_reply_error_is_temporary(&err);
            warn!(
                error = %err,
                uid = msg.uid,
                thread_id = %tid,
                retryable,
                "failed to relay email reply to IRC"
            );
            if retryable {
                BridgeReply::Retry(err)
            } else {
                telemetry().replies_rejected += 1;
                BridgeReply::Refused(err)
            }
        }
    }
}

/// Whether a refused IRC reply can work later. The racer returns text, and every other refusal
/// is about the message or its target, so it stays refused.
#[cfg(feature = "racer")]
fn bridge_reply_error_is_temporary(err: &str) -> bool {
    ["kill-switch", "not currently connected", "queue closed"]
        .iter()
        .any(|text| err.contains(text))
}

pub(super) const EMAIL_ALERT_COOLDOWNS_KV_KEY: &str = "email_alert_cooldowns";

pub(super) const EMAIL_INDEXER_DEGRADED_COOLDOWN_SECS: i64 = 6 * 3600;

pub(super) const EMAIL_REPEAT_EVENT_COOLDOWN_SECS: i64 = 15 * 60;

pub(super) const EMAIL_COOLDOWN_RETENTION_SECS: i64 = 7 * 86_400;

/// Wait after a failed alert email before the same alert may be tried again.
pub(super) const EMAIL_FAILED_RETRY_SECS: i64 = 60;

/// Defense-in-depth deduplication and cooldown gate for outbound event emails.
///
/// Guarantees an unhealthy or flapping indexer cannot flood the user's inbox
/// across repeated RSS syncs or container restarts.
#[derive(Debug, Default)]
pub(super) struct EmailAlertGate {
    pub(super) degraded_indexers: std::collections::HashSet<String>,
    pub(super) last_sent_utc: std::collections::HashMap<String, chrono::DateTime<chrono::Utc>>,
    /// Alerts being sent, or waiting after a failed attempt. Not saved: only a sent email
    /// starts the cooldown.
    held_until: std::collections::HashMap<String, chrono::DateTime<chrono::Utc>>,
}

impl EmailAlertGate {
    pub(super) async fn load_from_db(db: &Database) -> Self {
        let mut gate = Self::default();
        if let Ok(Some(Value::Object(map))) = db.get_kv(EMAIL_ALERT_COOLDOWNS_KV_KEY).await {
            for (k, v) in map {
                if let Some(ts) = v
                    .as_str()
                    .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                    .map(|dt| dt.with_timezone(&chrono::Utc))
                {
                    gate.last_sent_utc.insert(k, ts);
                }
            }
        }
        if let Ok(rows) = db.list_indexer_health().await {
            for row in rows {
                if row.consecutive_failures > 0 {
                    let key = format!("indexer_degraded:{}", row.indexer_id);
                    gate.degraded_indexers.insert(row.indexer_id);
                    gate.last_sent_utc.entry(key).or_insert(row.updated_at);
                }
            }
        }
        gate
    }

    pub(super) fn mark_indexer_recovered(&mut self, indexer_id: &str) {
        self.degraded_indexers.remove(indexer_id);
    }

    /// The name an alert is repeated under and how long one email silences it.
    fn alert_cooldown(ev: &monarr_core::MonarrEvent) -> Option<(String, i64)> {
        match ev {
            monarr_core::MonarrEvent::IndexerHealthChanged {
                indexer_id,
                healthy: false,
                ..
            } => Some((
                format!("indexer_degraded:{indexer_id}"),
                EMAIL_INDEXER_DEGRADED_COOLDOWN_SECS,
            )),
            monarr_core::MonarrEvent::ReleaseBlocklisted {
                release_title,
                reason,
                ..
            } => Some((
                format!("blocklist:{release_title}:{reason}"),
                EMAIL_REPEAT_EVENT_COOLDOWN_SECS,
            )),
            monarr_core::MonarrEvent::GuardianAction {
                info_hash,
                action,
                dry_run: false,
                ..
            } => Some((
                format!("guardian:{action}:{info_hash}"),
                EMAIL_REPEAT_EVENT_COOLDOWN_SECS,
            )),
            _ => None,
        }
    }

    /// True when `ev` should be emailed now. The caller must report the result to
    /// `finish_send`.
    pub(super) fn should_send(
        &mut self,
        ev: &monarr_core::MonarrEvent,
        now: chrono::DateTime<chrono::Utc>,
    ) -> bool {
        if let monarr_core::MonarrEvent::IndexerHealthChanged {
            indexer_id,
            healthy: true,
            ..
        } = ev
        {
            self.mark_indexer_recovered(indexer_id);
            return false;
        }
        let Some((key, cooldown_secs)) = Self::alert_cooldown(ev) else {
            return matches!(
                ev,
                monarr_core::MonarrEvent::FileImported { .. }
                    | monarr_core::MonarrEvent::IrcMentioned { .. }
            );
        };
        if self.held_until.get(&key).is_some_and(|until| now < *until) {
            return false;
        }
        if let monarr_core::MonarrEvent::IndexerHealthChanged { indexer_id, .. } = ev {
            if !self.degraded_indexers.insert(indexer_id.clone()) {
                return false;
            }
        }
        if self
            .last_sent_utc
            .get(&key)
            .is_some_and(|prev| (now - *prev).num_seconds() < cooldown_secs)
        {
            return false;
        }
        self.held_until
            .insert(key, now + chrono::Duration::seconds(cooldown_secs));
        true
    }

    /// Start the cooldown for a sent alert. A failed one may be tried again shortly.
    pub(super) async fn finish_send(
        &mut self,
        db: &Database,
        ev: &monarr_core::MonarrEvent,
        sent: bool,
        now: chrono::DateTime<chrono::Utc>,
    ) {
        let Some((key, _)) = Self::alert_cooldown(ev) else {
            return;
        };
        if sent {
            self.held_until.remove(&key);
            self.last_sent_utc.insert(key, now);
            self.persist_to_db(db, now).await;
            return;
        }
        self.held_until.insert(
            key,
            now + chrono::Duration::seconds(EMAIL_FAILED_RETRY_SECS),
        );
        if let monarr_core::MonarrEvent::IndexerHealthChanged { indexer_id, .. } = ev {
            self.degraded_indexers.remove(indexer_id);
        }
    }

    pub(super) async fn persist_to_db(
        &mut self,
        db: &Database,
        now: chrono::DateTime<chrono::Utc>,
    ) {
        self.last_sent_utc
            .retain(|_, ts| (now - *ts).num_seconds() <= EMAIL_COOLDOWN_RETENTION_SECS);
        self.held_until.retain(|_, until| now < *until);
        let mut obj = serde_json::Map::with_capacity(self.last_sent_utc.len());
        for (k, ts) in &self.last_sent_utc {
            obj.insert(k.clone(), Value::String(ts.to_rfc3339()));
        }
        let _ = db
            .set_kv(EMAIL_ALERT_COOLDOWNS_KV_KEY, &Value::Object(obj))
            .await;
    }
}

pub(super) async fn load_email_event_context(
    db: &Database,
    ev: &monarr_core::MonarrEvent,
) -> Option<crate::email_template::EmailEventContext> {
    let monarr_core::MonarrEvent::FileImported {
        catalog_item_id,
        dest_path,
        ..
    } = ev
    else {
        return None;
    };

    let mut ctx = crate::email_template::EmailEventContext {
        file_size_bytes: tokio::fs::metadata(dest_path).await.ok().map(|m| m.len()),
        ..Default::default()
    };

    if let Ok(Some(item)) = db.get_catalog_item(catalog_item_id).await {
        ctx.item_title = Some(item.title);
        ctx.item_year = item.year;
        if !item.quality_profile.trim().is_empty() {
            ctx.quality_profile = Some(item.quality_profile);
        }
        ctx.network_or_studio = item
            .metadata_json
            .get("network")
            .or_else(|| item.metadata_json.get("studio"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        ctx.overview = item
            .metadata_json
            .get("overview")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        ctx.poster_url = item
            .metadata_json
            .get("poster_url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| {
                item.metadata_json
                    .get("images")
                    .and_then(Value::as_array)
                    .and_then(|imgs| {
                        imgs.iter().find_map(|img| {
                            let is_poster = img
                                .get("coverType")
                                .and_then(Value::as_str)
                                .is_some_and(|t| t.eq_ignore_ascii_case("poster"));
                            if !is_poster {
                                return None;
                            }
                            img.get("remoteUrl")
                                .or_else(|| img.get("url"))
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(ToOwned::to_owned)
                        })
                    })
            });
    }

    Some(ctx)
}

pub(super) fn trigger_wan_home_if_needed(
    globe: &Arc<crate::globe::GlobeService>,
    cfg: &MonarrConfig,
) {
    if cfg.globe.auto_detect_wan_home
        && (cfg.globe.home_lat.is_none() || cfg.globe.home_lon.is_none())
        && !globe.has_auto_home()
    {
        let globe_wan = Arc::clone(globe);
        tokio::spawn(async move {
            let _ = globe_wan.detect_wan_home(true, false).await;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;
    use tokio::sync::Mutex as AsyncMutex;

    async fn spawn_local_smtp_sink(
        drop_lost_ack: Arc<AtomicBool>,
    ) -> (
        u16,
        Arc<AsyncMutex<Vec<String>>>,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let delivered = Arc::new(AsyncMutex::new(Vec::new()));
        let delivered_clone = Arc::clone(&delivered);
        let handle = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let drop_flag = Arc::clone(&drop_lost_ack);
                let out = Arc::clone(&delivered_clone);
                tokio::spawn(async move {
                    let (rd, mut wr) = tokio::io::split(stream);
                    let mut reader = BufReader::new(rd);
                    let _ = wr.write_all(b"220 127.0.0.1 MockSMTP\r\n").await;
                    let mut rcpt = String::new();
                    let mut in_data = false;
                    let mut line = String::new();
                    loop {
                        line.clear();
                        let Ok(n) = reader.read_line(&mut line).await else {
                            break;
                        };
                        if n == 0 {
                            break;
                        }
                        if in_data {
                            if line.trim_end_matches(['\r', '\n']) == "." {
                                in_data = false;
                                if rcpt == "lost@example.test" && drop_flag.load(Ordering::SeqCst) {
                                    // Lose acknowledgment after DATA body completes.
                                    break;
                                }
                                out.lock().await.push(rcpt.clone());
                                let _ = wr.write_all(b"250 Queued\r\n").await;
                            }
                            continue;
                        }
                        let upper = line.to_ascii_uppercase();
                        if upper.starts_with("EHLO") || upper.starts_with("HELO") {
                            let _ = wr.write_all(b"250-127.0.0.1\r\n250 AUTH PLAIN\r\n").await;
                        } else if upper.starts_with("AUTH PLAIN") {
                            let _ = wr.write_all(b"235 Auth OK\r\n").await;
                        } else if upper.starts_with("MAIL FROM:") {
                            let _ = wr.write_all(b"250 OK\r\n").await;
                        } else if upper.starts_with("RCPT TO:") {
                            rcpt = line[8..]
                                .trim()
                                .trim_matches(['<', '>', '\r', '\n'])
                                .to_string();
                            let _ = wr.write_all(b"250 OK\r\n").await;
                        } else if upper.starts_with("DATA") {
                            in_data = true;
                            let _ = wr.write_all(b"354 End data with .\r\n").await;
                        } else if upper.starts_with("QUIT") {
                            let _ = wr.write_all(b"221 Bye\r\n").await;
                            break;
                        } else {
                            let _ = wr.write_all(b"250 OK\r\n").await;
                        }
                    }
                });
            }
        });
        (port, delivered, handle)
    }

    #[tokio::test]
    async fn w09_smtp_fallback_per_recipient_held_and_zero_repeat_delivery_on_reopen() {
        let drop_lost_ack = Arc::new(AtomicBool::new(true));
        let (smtp_port, delivered, smtp_task) =
            spawn_local_smtp_sink(Arc::clone(&drop_lost_ack)).await;

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("w09-smtp-fallback.db");
        let media_path = dir.path().join("Podcast - Ep 1.mp3");
        std::fs::write(&media_path, b"w09-smtp-media-payload").unwrap();

        let email_cfg = monarr_core::config::EmailConfig {
            enabled: true,
            mode: "smtp".into(),
            address: Some("sender@example.test".into()),
            notify_to: vec!["ok@example.test".into(), "lost@example.test".into()],
            notify_on_events: true,
            smtp_host: Some("127.0.0.1".into()),
            smtp_port,
            smtp_tls: false,
            username: Some("sender@example.test".into()),
            password: Some(monarr_core::SecretString::from("test-pass")),
            ..Default::default()
        };

        let mf_id = "mf-w09-smtp-1";
        {
            let db1 = Database::open(&db_path).unwrap();
            let now = chrono::Utc::now();
            db1.upsert_catalog_item(&monarr_core::CatalogItem {
                id: "cat-smtp-1".into(),
                kind: monarr_core::MediaKind::ChannelFeed,
                title: "W09 Cast".into(),
                year: None,
                external_id: None,
                monitored: true,
                quality_profile: "default".into(),
                root_path: dir.path().to_path_buf(),
                status: "available".into(),
                metadata_json: serde_json::json!({}),
                created_at: now,
                updated_at: now,
            })
            .await
            .unwrap();

            #[cfg(unix)]
            let (dev, ino) = {
                use std::os::unix::fs::MetadataExt as _;
                let meta = std::fs::metadata(&media_path).unwrap();
                (meta.dev(), meta.ino())
            };
            #[cfg(not(unix))]
            let (dev, ino) = (0, 0);
            db1.insert_media_file(&monarr_db::MediaFileEntry {
                id: mf_id.into(),
                catalog_item_id: "cat-smtp-1".into(),
                path: media_path.clone(),
                size_bytes: 22,
                dev,
                ino,
                quality_label: "rss".into(),
                score: 100,
                source_info_hash: None,
                imported_at: now,
            })
            .await
            .unwrap();
            db1.record_import_event(&monarr_core::MonarrEvent::FileImported {
                catalog_item_id: "cat-smtp-1".into(),
                kind: monarr_core::MediaKind::ChannelFeed,
                source_path: dir.path().join(".staging/ep1.part"),
                dest_path: media_path.clone(),
                hardlinked: false,
                media_file_id: Some(mf_id.into()),
                is_upgrade: false,
                quality_label: Some("rss".into()),
                release_group: None,
                custom_format_score: None,
                season: None,
                episode: None,
                at: now,
            })
            .await
            .unwrap();

            assert!(send_import_email(&db1, mf_id, &email_cfg).await.is_err());

            // Recipient 1 confirmed sent; recipient 2 lost ack -> visible `held` (`smtp_unconfirmed`).
            assert_eq!(delivered.lock().await.as_slice(), &["ok@example.test"]);
            let held = db1.reconcilable_import_effects().await.unwrap();
            assert_eq!(held.len(), 1);
            assert_eq!(held[0].0, mf_id);
            assert_eq!(held[0].1, "smtp_unconfirmed");
            let states = db1.import_recipient_states(mf_id).await.unwrap();
            assert_eq!(states.iter().filter(|(_, s)| s == "sent").count(), 1);
            assert_eq!(states.iter().filter(|(_, s)| s == "uncertain").count(), 1);
        }

        // Reopen: held stays out of naive due queue (`due_import_effects` empty),
        // then explicit retry reconciliation sends ONLY to uncertain recipient (`0` repeats to `ok@example.test`).
        let db2 = Database::open(&db_path).unwrap();
        assert!(db2.due_import_effects().await.unwrap().is_empty());
        drop_lost_ack.store(false, Ordering::SeqCst);
        assert!(db2.reconcile_smtp_held_effect(mf_id, false).await.unwrap());
        send_import_email(&db2, mf_id, &email_cfg).await.unwrap();

        let sent_addrs = delivered.lock().await;
        assert_eq!(
            sent_addrs
                .iter()
                .filter(|a| a.as_str() == "ok@example.test")
                .count(),
            1,
            "confirmed SMTP recipient must receive 0 repeat deliveries across reopen"
        );
        assert_eq!(
            sent_addrs
                .iter()
                .filter(|a| a.as_str() == "lost@example.test")
                .count(),
            1
        );
        assert!(db2.reconcilable_import_effects().await.unwrap().is_empty());
        let final_state: String = db2
            .with_conn(move |conn| {
                conn.query_row(
                    "SELECT state FROM import_effects WHERE media_file_id = ?1",
                    [mf_id],
                    |r| r.get(0),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
            .unwrap();
        assert_eq!(final_state, "done");

        smtp_task.abort();
    }

    #[tokio::test]
    async fn failed_alert_email_keeps_the_cooldown_free_but_waits_before_retrying() {
        let db = Database::open_in_memory().expect("in-memory db");
        let t0 = chrono::Utc::now();
        let secs = |n| t0 + chrono::Duration::seconds(n);
        let outage = monarr_core::MonarrEvent::IndexerHealthChanged {
            indexer_id: "idx".into(),
            healthy: false,
            reason: None,
            at: t0,
        };
        let guardian = monarr_core::MonarrEvent::GuardianAction {
            info_hash: "ab".repeat(20),
            action: "pause".into(),
            dry_run: false,
            reason: "ratio".into(),
            at: t0,
        };
        for ev in [&outage, &guardian] {
            let mut gate = EmailAlertGate::load_from_db(&db).await;
            assert!(gate.should_send(ev, t0));
            assert!(!gate.should_send(ev, secs(1)), "still being sent");

            gate.finish_send(&db, ev, false, secs(2)).await;
            assert!(!gate.should_send(ev, secs(30)), "waits before a retry");
            assert!(
                EmailAlertGate::load_from_db(&db)
                    .await
                    .should_send(ev, secs(30)),
                "a restart must not read a failed email as sent"
            );
            assert!(gate.should_send(ev, secs(63)), "retried after the wait");

            gate.finish_send(&db, ev, true, secs(64)).await;
            assert!(!gate.should_send(ev, secs(600)), "sent: cooldown applies");
            assert!(
                !EmailAlertGate::load_from_db(&db)
                    .await
                    .should_send(ev, secs(600)),
                "the cooldown survives a restart"
            );
        }
    }

    #[cfg(feature = "racer")]
    #[test]
    fn only_connection_problems_leave_a_bridge_reply_for_later() {
        for err in [
            "IRC emergency kill-switch is active for this network; outbound replies disabled",
            "IRC network 'btn' is not currently connected",
            "IRC outbound queue closed for 'btn'",
        ] {
            assert!(bridge_reply_error_is_temporary(err), "{err}");
        }
        for err in [
            "invalid IRC reply target",
            "outbound IRC replies to '#x' are blocked by policy",
            "slash IRC commands are rejected for safety",
            "reply contained no non-empty text lines",
        ] {
            assert!(!bridge_reply_error_is_temporary(err), "{err}");
        }
    }

    #[cfg(all(feature = "plex", feature = "media-library"))]
    #[tokio::test]
    async fn stream_deferral_clears_without_an_event_when_plex_stops_answering() {
        let mut cfg = MonarrConfig::default();
        cfg.plex.enabled = true;
        cfg.plex.defer_maintenance_during_streams = true;
        let events = EventBus::new(8);
        // This engine has no live session, as after an outage.
        let plex = monarr_plex::PlexEngine::new(
            &cfg,
            Database::open_in_memory().expect("in-memory db"),
            events.clone(),
            b"test-hmac-secret".to_vec(),
        )
        .await
        .expect("plex engine");
        // Set by an event from before the outage.
        let flag = Arc::new(AtomicBool::new(true));
        let cancel = tokio_util::sync::CancellationToken::new();
        let task = tokio::spawn(track_stream_deferral(
            Arc::clone(&flag),
            events.subscribe(),
            Arc::new(tokio::sync::RwLock::new(cfg)),
            plex,
            std::time::Duration::from_millis(10),
            cancel.clone(),
        ));

        // Twice, so a single check at startup is not enough.
        for _ in 0..2 {
            tokio::time::timeout(std::time::Duration::from_secs(30), async {
                while flag.load(Ordering::SeqCst) {
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("the timer clears the flag");
            flag.store(true, Ordering::SeqCst);
        }

        cancel.cancel();
        task.await.expect("task ends on cancel");
    }

    #[test]
    fn fallback_import_poll_delay_backs_off_with_bounded_jitter() {
        let d0 = fallback_import_poll_delay(0, 0);
        let d1 = fallback_import_poll_delay(1, 0);
        let d2 = fallback_import_poll_delay(2, 0);
        let d4 = fallback_import_poll_delay(4, 0);
        let d9 = fallback_import_poll_delay(9, 12345);
        assert!(d0.as_secs() >= 5 && d0.as_secs() <= 6);
        assert!(d1.as_secs() >= 10 && d1.as_secs() <= 12);
        assert!(d2.as_secs() >= 20 && d2.as_secs() <= 24);
        assert!(d4.as_secs() >= 60 && d4.as_secs() <= 72);
        assert!(d9.as_secs() >= 60 && d9.as_secs() <= 72);
    }

    #[test]
    fn globe_collector_pauses_when_zero_viewers_and_history_disabled() {
        let cache = GlobeInputsCache::new();
        assert_eq!(active_globe_ws_viewers(&cache, 500), 0);
        assert!(!globe_collector_should_poll(true, false, 0));
        assert!(!globe_collector_should_poll(false, true, 2));
        assert!(globe_collector_should_poll(true, true, 0));
        assert!(globe_collector_should_poll(true, false, 1));

        // Simulating an active `/ws/globe` viewer refreshing `GlobeInputsCache`:
        let gen = cache.current_gen();
        cache.store_if_gen(gen, Vec::new(), Vec::new());
        assert_eq!(active_globe_ws_viewers(&cache, 500), 1);
        assert!(globe_collector_should_poll(
            true,
            false,
            active_globe_ws_viewers(&cache, 500)
        ));

        // Once the viewer disconnects and the snapshot ages past `2 * tick_ms + 3_000ms`,
        // viewer count drops back to 0 so idle NAS disks can spin down.
        {
            let mut guard = cache.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(ref mut snap) = guard.1 {
                snap.fetched_at -= std::time::Duration::from_secs(15);
            }
        }
        assert_eq!(active_globe_ws_viewers(&cache, 500), 0);
        assert!(!globe_collector_should_poll(
            true,
            false,
            active_globe_ws_viewers(&cache, 500)
        ));
    }
}
