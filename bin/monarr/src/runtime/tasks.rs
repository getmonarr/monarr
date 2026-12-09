#[allow(unused_imports)]
use super::*;

impl MonarrRuntime {
    pub(super) fn spawn_core_background_tasks(
        self: &Arc<Self>,
        cfg: &MonarrConfig,
        triage_events: EventBus,
        email_events: EventBus,
        #[allow(unused_variables)] defer_events: EventBus,
        #[allow(unused_variables)] stream_defer_flag: Arc<std::sync::atomic::AtomicBool>,
        core_tasks: &mut Vec<(&'static str, tokio::task::JoinHandle<()>)>,
    ) {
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
        let heartbeat_handle = crate::auto_triage::spawn_burnin_telemetry_heartbeat(
            heartbeat_data_dir,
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
            let maint_db = runtime.db.clone();
            let maint_tel = runtime.telemetry_db.clone();
            let maint_cfg = Arc::clone(&runtime.config);
            let last_watch_prune = Arc::new(std::sync::atomic::AtomicI64::new(0));
            let retain_days = cfg.globe.history_hourly_retention_days.max(1) as i64;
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
                        if let Err(err) = maint_tel.prune_older_than(retain_days).await {
                            warn!(error = %err, "periodic telemetry_db prune failed");
                        }
                        let now = chrono::Utc::now();
                        let last_ts = last_watch_prune.load(std::sync::atomic::Ordering::Relaxed);
                        if last_ts == 0 || (now.timestamp() - last_ts) >= 24 * 3600 {
                            let watch_retain_days = {
                                let c = maint_cfg.read().await;
                                i64::from(c.arr.telemetry.retain_days.max(1))
                            };
                            let cutoff = now - chrono::Duration::days(watch_retain_days);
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
                        }
                        if let Err(err) = maint_db
                            .with_conn(|c| {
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
            loop {
                tokio::select! {
                    _ = email_cancel.cancelled() => break,
                    recv = rx.recv() => {
                        match recv {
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
                                            let assistant_url = cfg_snapshot
                                                .web
                                                .assistant_url
                                                .clone()
                                                .unwrap_or_else(|| "http://127.0.0.1:8788".into());
                                            let own_nick = cfg_snapshot
                                                .racer
                                                .irc_networks
                                                .iter()
                                                .find(|n| n.name.eq_ignore_ascii_case(&network))
                                                .map(|n| n.nick.clone())
                                                .unwrap_or_else(|| "testusr".into());
                                            tokio::spawn(async move {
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
                                                let ai_summary = if bcfg.summarize_with_assistant {
                                                    crate::email::summarize_irc_context_via_assistant(
                                                        &assistant_url,
                                                        &json!({
                                                            "network": network,
                                                            "channel": channel,
                                                            "nick": own_nick,
                                                            "sender": sender,
                                                            "is_direct_message": is_direct_message,
                                                            "trigger_message": message,
                                                            "context_lines": tail_ctx,
                                                        }),
                                                    )
                                                    .await
                                                    .ok()
                                                } else {
                                                    None
                                                };

                                                let rendered =
                                                    crate::email_template::render_irc_bridge_email(
                                                        &network,
                                                        &channel,
                                                        &sender,
                                                        is_direct_message,
                                                        &message,
                                                        tail_ctx,
                                                        ai_summary.as_deref(),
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
                                tokio::spawn(async move {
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
                                alert_gate.persist_to_db(&email_db, now).await;
                                let db_clone = email_db.clone();
                                tokio::spawn(async move {
                                    let ctx = load_email_event_context(&db_clone, &ev).await;
                                    let Some(rendered) = crate::email_template::render_event_notification(
                                        &ev,
                                        ctx.as_ref(),
                                    ) else {
                                        return;
                                    };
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
                                });
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                                warn!(skipped, "email notification event subscriber lagged");
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                        }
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
            let poll_racer = runtime.racer.clone();
            let poll_tel = Arc::clone(&runtime.irc_bridge_telemetry);
            runtime
                .racer
                .attach_extra_task(Arc::new(move |bridge_cancel| {
                    let poll_cfg = Arc::clone(&poll_cfg);
                    let poll_db = poll_db.clone();
                    let poll_racer = poll_racer.clone();
                    let poll_tel = Arc::clone(&poll_tel);
                    Box::pin(async move {
                        loop {
                            if bridge_cancel.is_cancelled() {
                                break;
                            }
                            let bcfg = poll_cfg.read().await.racer.irc_bridge.clone();
                            let sleep_secs = if bcfg.enabled {
                                bcfg.poll_interval_secs.max(10)
                            } else {
                                30
                            };

                            if bcfg.enabled {
                                let poll_ts = chrono::Utc::now().to_rfc3339();
                                match crate::email::fetch_unseen_imap_messages(&bcfg).await {
                                    Ok(messages) => {
                                        {
                                            let mut guard =
                                                poll_tel.lock().unwrap_or_else(|e| e.into_inner());
                                            guard.last_poll_at = Some(poll_ts);
                                            guard.last_error = None;
                                        }
                                        if !messages.is_empty() {
                                            let mut seen_uids =
                                                crate::email::load_seen_uids(&poll_db)
                                                    .await
                                                    .unwrap_or_default();
                                            let mut seen_dirty = false;
                                            let allowed: Vec<String> =
                                                if !bcfg.allowed_reply_senders.is_empty() {
                                                    bcfg.allowed_reply_senders
                                                        .iter()
                                                        .map(|s| s.trim().to_ascii_lowercase())
                                                        .collect()
                                                } else {
                                                    bcfg.notify_to
                                                        .iter()
                                                        .map(|s| s.trim().to_ascii_lowercase())
                                                        .collect()
                                                };

                                            for msg in messages {
                                                if seen_uids.contains(&msg.uid) {
                                                    continue;
                                                }
                                                seen_uids.push(msg.uid);
                                                seen_dirty = true;

                                                let sender_email = msg
                                                    .from
                                                    .as_deref()
                                                    .and_then(crate::email::extract_bare_email);
                                                let sender_ok = sender_email.as_deref().is_some_and(
                                                    |e| allowed.iter().any(|a| a == e),
                                                );
                                                let auth_ok =
                                                    crate::email::verify_inbound_bridge_email_auth(
                                                        &msg,
                                                        sender_email.as_deref(),
                                                        bcfg.trusted_authserv_id.as_deref(),
                                                        bcfg.require_dkim_or_spf_pass,
                                                    );
                                                if !sender_ok || !auth_ok {
                                                    let mut guard = poll_tel
                                                        .lock()
                                                        .unwrap_or_else(|e| e.into_inner());
                                                    guard.replies_rejected += 1;
                                                    warn!(
                                                        uid = msg.uid,
                                                        sender_ok,
                                                        auth_ok,
                                                        "rejected inbound IRC bridge email (unauthorized sender or missing DKIM/SPF)"
                                                    );
                                                    continue;
                                                }

                                                if let Some(auto_reason) =
                                                    crate::email::is_automated_or_bounce_email(&msg)
                                                {
                                                    let mut guard = poll_tel
                                                        .lock()
                                                        .unwrap_or_else(|e| e.into_inner());
                                                    guard.replies_rejected += 1;
                                                    warn!(
                                                        uid = msg.uid,
                                                        reason = auto_reason,
                                                        "rejected automated/vacation/bounce IRC bridge email"
                                                    );
                                                    continue;
                                                }

                                                let Some(tid) = crate::email::extract_thread_id(
                                                    msg.in_reply_to.as_deref(),
                                                    msg.references.as_deref(),
                                                    &msg.subject,
                                                ) else {
                                                    let mut guard = poll_tel
                                                        .lock()
                                                        .unwrap_or_else(|e| e.into_inner());
                                                    guard.replies_rejected += 1;
                                                    warn!(uid = msg.uid, "rejected inbound IRC bridge email without valid thread ID");
                                                    continue;
                                                };

                                                let Ok(Some(thread)) =
                                                    crate::email::lookup_irc_bridge_thread(
                                                        &poll_db, &tid,
                                                    )
                                                    .await
                                                else {
                                                    let mut guard = poll_tel
                                                        .lock()
                                                        .unwrap_or_else(|e| e.into_inner());
                                                    guard.replies_rejected += 1;
                                                    warn!(uid = msg.uid, thread_id = %tid, "unknown IRC bridge thread ID");
                                                    continue;
                                                };

                                                let reply_lines =
                                                    crate::email::extract_clean_email_reply(
                                                        &msg.text_body,
                                                        bcfg.max_reply_lines,
                                                    );
                                                if reply_lines.is_empty() {
                                                    continue;
                                                }

                                                let reply_proof =
                                                    monarr_racer::EmailBridgeReplyProof {
                                                        email_uid: msg.uid,
                                                        thread_id: tid.clone(),
                                                        sender_email: sender_email
                                                            .clone()
                                                            .unwrap_or_default(),
                                                    };
                                                match poll_racer.send_irc_reply(
                                                    &thread.network,
                                                    &thread.target,
                                                    reply_lines,
                                                    &bcfg.blocked_outbound_channels,
                                                    reply_proof,
                                                ) {
                                                    Ok(_cnt) => {
                                                        let mut guard = poll_tel
                                                            .lock()
                                                            .unwrap_or_else(|e| e.into_inner());
                                                        guard.replies_relayed += 1;
                                                        guard.last_reply_at = Some(
                                                            chrono::Utc::now().to_rfc3339(),
                                                        );
                                                    }
                                                    Err(err) => {
                                                        let mut guard = poll_tel
                                                            .lock()
                                                            .unwrap_or_else(|e| e.into_inner());
                                                        guard.replies_rejected += 1;
                                                        guard.last_error = Some(err.clone());
                                                        warn!(error = %err, thread_id = %tid, "failed to relay email reply to IRC");
                                                    }
                                                }
                                            }

                                            if seen_dirty {
                                                let _ =
                                                    crate::email::save_seen_uids(&poll_db, &seen_uids)
                                                        .await;
                                            }
                                        }
                                    }
                                    Err(err) => {
                                        let mut guard =
                                            poll_tel.lock().unwrap_or_else(|e| e.into_inner());
                                        guard.last_poll_at = Some(poll_ts);
                                        guard.last_error = Some(err.to_string());
                                        warn!(error = %err, "IRC email bridge IMAP poll failed");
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

        #[cfg(any(feature = "media-tv", feature = "media-movies"))]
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
                feature = "media-tv",
                feature = "media-movies",
                feature = "retention"
            )
        ))]
        {
            let stream_flag = Arc::clone(&stream_defer_flag);
            let mut rx = defer_events.subscribe();
            let d_cfg = Arc::clone(&runtime.config);
            let defer_cancel = runtime.core_cancel.child_token();
            let defer_handle = tokio::spawn(async move {
                loop {
                    tokio::select! {
                        _ = defer_cancel.cancelled() => break,
                        Ok(ev) = rx.recv() => {
                            if let monarr_core::MonarrEvent::PlexSessionUpdated { active_count, .. } = ev {
                                let defer_enabled = d_cfg
                                    .read()
                                    .await
                                    .effective_plex_config()
                                    .defer_maintenance_during_streams;
                                stream_flag.store(
                                    defer_enabled && active_count > 0,
                                    std::sync::atomic::Ordering::SeqCst,
                                );
                            }
                        }
                    }
                }
            });
            core_tasks.push(("stream_deferral", defer_handle));
        }
    }

    pub(super) fn spawn_globe_collector_task(
        self: &Arc<Self>,
        #[allow(unused_variables)] core_tasks: &mut Vec<(
            &'static str,
            tokio::task::JoinHandle<()>,
        )>,
    ) {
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
                    let (globe_enabled, history_enabled, flush_secs, retain_days) = {
                        let c = g_cfg.read().await;
                        (
                            c.globe.enabled,
                            c.globe.history_enabled,
                            c.globe.history_flush_secs.clamp(15, 600),
                            c.globe.history_hourly_retention_days.max(1),
                        )
                    };
                    if globe_enabled {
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
                            if ticks % 60 == 0 {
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

pub(super) const EMAIL_ALERT_COOLDOWNS_KV_KEY: &str = "email_alert_cooldowns";

pub(super) const EMAIL_INDEXER_DEGRADED_COOLDOWN_SECS: i64 = 6 * 3600;

pub(super) const EMAIL_REPEAT_EVENT_COOLDOWN_SECS: i64 = 15 * 60;

pub(super) const EMAIL_COOLDOWN_RETENTION_SECS: i64 = 7 * 86_400;

/// Defense-in-depth deduplication and cooldown gate for outbound event emails.
///
/// Guarantees an unhealthy or flapping indexer cannot flood the user's inbox
/// across repeated RSS syncs or container restarts.
#[derive(Debug, Default)]
pub(super) struct EmailAlertGate {
    pub(super) degraded_indexers: std::collections::HashSet<String>,
    pub(super) last_sent_utc: std::collections::HashMap<String, chrono::DateTime<chrono::Utc>>,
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

    pub(super) fn should_send(
        &mut self,
        ev: &monarr_core::MonarrEvent,
        now: chrono::DateTime<chrono::Utc>,
    ) -> bool {
        match ev {
            monarr_core::MonarrEvent::IndexerHealthChanged {
                indexer_id,
                healthy: true,
                ..
            } => {
                self.degraded_indexers.remove(indexer_id);
                false
            }
            monarr_core::MonarrEvent::IndexerHealthChanged {
                indexer_id,
                healthy: false,
                ..
            } => {
                if self.degraded_indexers.contains(indexer_id) {
                    return false;
                }
                let key = format!("indexer_degraded:{indexer_id}");
                self.degraded_indexers.insert(indexer_id.clone());
                if let Some(prev) = self.last_sent_utc.get(&key) {
                    if (now - *prev).num_seconds() < EMAIL_INDEXER_DEGRADED_COOLDOWN_SECS {
                        return false;
                    }
                }
                self.last_sent_utc.insert(key, now);
                true
            }
            monarr_core::MonarrEvent::ReleaseBlocklisted {
                release_title,
                reason,
                ..
            } => {
                let key = format!("blocklist:{release_title}:{reason}");
                if let Some(prev) = self.last_sent_utc.get(&key) {
                    if (now - *prev).num_seconds() < EMAIL_REPEAT_EVENT_COOLDOWN_SECS {
                        return false;
                    }
                }
                self.last_sent_utc.insert(key, now);
                true
            }
            monarr_core::MonarrEvent::GuardianAction {
                info_hash,
                action,
                dry_run: false,
                ..
            } => {
                let key = format!("guardian:{action}:{info_hash}");
                if let Some(prev) = self.last_sent_utc.get(&key) {
                    if (now - *prev).num_seconds() < EMAIL_REPEAT_EVENT_COOLDOWN_SECS {
                        return false;
                    }
                }
                self.last_sent_utc.insert(key, now);
                true
            }
            monarr_core::MonarrEvent::FileImported { .. }
            | monarr_core::MonarrEvent::IrcMentioned { .. } => true,
            _ => false,
        }
    }

    pub(super) async fn persist_to_db(
        &mut self,
        db: &Database,
        now: chrono::DateTime<chrono::Utc>,
    ) {
        self.last_sent_utc
            .retain(|_, ts| (now - *ts).num_seconds() <= EMAIL_COOLDOWN_RETENTION_SECS);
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
