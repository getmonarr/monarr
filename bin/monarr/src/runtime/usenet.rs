//! A single module owns native Usenet transfers.
//! The BitTorrent module can be disabled or restarted independently.
use super::*;
use monarr_core::config::UsenetConfig;
use monarr_core::Module;
use monarr_usenet::UsenetEngine;

struct ArchiveVault {
    db: Database,
    vault: SecretVault,
}

#[async_trait]
impl monarr_usenet::ArchivePasswords for ArchiveVault {
    async fn for_native_job(&self, id: &str) -> Result<Option<SecretString>> {
        let slot = format!("usenet.archive.{id}");
        if !monarr_core::is_usenet_archive_slot(&slot) {
            return Err(MonarrError::Policy("invalid archive job identity".into()));
        }
        let Some(blob) = self.db.get_vault_secret_blob(&slot).await? else {
            return Ok(None);
        };
        self.vault
            .open(&slot, &blob.ciphertext, &blob.nonce)
            .map(Some)
    }
}

pub(super) struct UsenetModule {
    native: Arc<UsenetEngine>,
}

fn invalid_nntp_credential(raw: &str) -> bool {
    let trimmed = raw.trim();
    trimmed.is_empty()
        || trimmed.starts_with("${")
        || trimmed == "[REDACTED]"
        || raw.contains(['\r', '\n', '\0'])
}

impl UsenetModule {
    pub(super) fn build(
        cfg: &UsenetConfig,
        web: &Arc<RwLock<monarr_core::config::WebConfig>>,
        db: &Database,
        vault: &SecretVault,
        events: &EventBus,
        router: &TransferRouter,
        admission: &SharedAdmissionController,
    ) -> Result<Self> {
        cfg.validate_native_only()?;
        for server in &cfg.servers {
            let invalid_username = server
                .username
                .as_deref()
                .is_some_and(invalid_nntp_credential);
            let invalid_password = server
                .password
                .as_ref()
                .is_some_and(|password| invalid_nntp_credential(password.expose_secret()));
            if invalid_username
                || invalid_password
                || (server.username.is_some() != server.password.is_some())
            {
                return Err(MonarrError::Config(
                    "incomplete or unresolved NNTP credentials".into(),
                ));
            }
        }
        let mut engine = UsenetEngine::new_with_db(cfg.clone(), db.clone())
            .with_consumer_scope(Arc::downgrade(web))
            .with_admission(admission.clone())
            .with_events(events.clone());
        if cfg.processing.encrypted_zip {
            engine = engine.with_archive_passwords(Arc::new(ArchiveVault {
                db: db.clone(),
                vault: vault.clone(),
            }));
        }
        let native = Arc::new(engine);
        router.set_usenet_default(cfg.default_instance.clone());
        Ok(Self { native })
    }

    pub(super) fn native_queue(&self) -> Result<&UsenetEngine> {
        Ok(&self.native)
    }

    pub(super) async fn job(
        &self,
        instance: &str,
        hash: &str,
        edit: Option<monarr_core::UsenetJobEdit>,
    ) -> Result<Value> {
        if instance == "usenet" {
            let engine = self.native_queue()?;
            if let Some(cmd) = edit {
                if cmd.remote_id.is_some() {
                    return Err(MonarrError::Policy("expected a native job".into()));
                }
                match cmd.operation {
                    monarr_core::UsenetJobOperation::Schedule {
                        priority,
                        resume_at,
                    } => {
                        engine
                            .set_group_schedule(hash, cmd.generation, priority, resume_at)
                            .await?;
                    }
                    monarr_core::UsenetJobOperation::Pause => {
                        engine
                            .set_operator_pause(hash, cmd.generation, true)
                            .await?;
                    }
                    monarr_core::UsenetJobOperation::Resume => {
                        engine
                            .set_operator_pause(hash, cmd.generation, false)
                            .await?;
                    }
                    _ => {
                        return Err(MonarrError::Policy("unsupported native queue edit".into()));
                    }
                }
            }
            let schedule = engine.group_schedule(hash).await?;
            let actions: &[&str] = if schedule.editable {
                match schedule.state {
                    monarr_core::TransferState::Queued => &["schedule", "pause"],
                    monarr_core::TransferState::Paused => &["schedule", "resume"],
                    _ => &[],
                }
            } else {
                &[]
            };
            return Ok(
                json!({"generation":schedule.added_at,"instance_id":instance,"info_hash":hash,
                "schedule":schedule,"actions":actions}),
            );
        }
        Err(MonarrError::NotFound(
            "unknown external Usenet instance".into(),
        ))
    }

    pub(super) async fn register(&self, router: &TransferRouter) {
        router.register_backend(self.native.clone()).await;
    }

    pub(super) async fn status(&self) -> Value {
        let native = self.native.status().await;
        json!({"native": native, "external_instances": Vec::<&str>::new()})
    }
}

#[async_trait]
impl Module for UsenetModule {
    fn id(&self) -> ModuleId {
        ModuleId::Usenet
    }
    fn display_name(&self) -> &'static str {
        "Usenet / NZB"
    }
    fn description(&self) -> &'static str {
        "Native NNTP downloads, optional confined repair and extraction"
    }

    async fn run(&self, cancel: CancellationToken) -> Result<()> {
        self.native.run(cancel).await
    }
}

const MAX_USENET_QUOTA_PROVIDERS: usize = 64;
const MAX_USENET_SCHEDULE_RULES: usize = 128;
const MAX_TIMED_PAUSE_SECS: u64 = 30 * 86_400;

fn manual_pause_sentinel_utc() -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::parse_from_rfc3339("9999-12-31T23:59:59Z")
        .expect("valid manual pause sentinel")
        .with_timezone(&chrono::Utc)
}

fn parse_provider_quota_policies(
    body: &Value,
) -> Result<Vec<monarr_usenet::compat::ProviderQuotaPolicy>> {
    let raw_list = if let Some(arr) = body.as_array() {
        arr
    } else if let Some(arr) = body.get("providers").and_then(Value::as_array) {
        arr
    } else {
        return Err(MonarrError::Parse(
            "usenet quotas payload must be an array or an object with 'providers' array".into(),
        ));
    };
    if raw_list.len() > MAX_USENET_QUOTA_PROVIDERS {
        return Err(MonarrError::Parse(format!(
            "usenet quotas cannot exceed {MAX_USENET_QUOTA_PROVIDERS} providers"
        )));
    }
    let mut policies = Vec::with_capacity(raw_list.len());
    for entry in raw_list {
        let Some(obj) = entry.as_object() else {
            return Err(MonarrError::Parse(
                "each provider quota entry must be a JSON object".into(),
            ));
        };
        let name = obj
            .get("name")
            .or_else(|| obj.get("provider_name"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty() && s.len() <= 128 && !s.chars().any(char::is_control))
            .ok_or_else(|| {
                MonarrError::Parse("provider quota requires valid 'name' (1..=128 chars)".into())
            })?
            .to_owned();
        let window_val = obj.get("window").cloned().unwrap_or_else(|| json!("daily"));
        let window: monarr_usenet::compat::QuotaWindow = serde_json::from_value(window_val)
            .map_err(|_| {
                MonarrError::Parse(
                    "provider quota 'window' must be 'daily', 'weekly', or 'monthly'".into(),
                )
            })?;
        let min_limit = monarr_usenet::nntp::MAX_BODY_WIRE_BYTES;
        let limit_bytes = obj
            .get("limit_bytes")
            .and_then(Value::as_u64)
            .filter(|&b| b >= min_limit)
            .ok_or_else(|| {
                MonarrError::Parse(format!(
                    "provider quota 'limit_bytes' must be at least {min_limit} bytes (16 MiB) for one BODY reservation"
                ))
            })?;
        policies.push(monarr_usenet::compat::ProviderQuotaPolicy {
            provider_name: name,
            window,
            limit_bytes,
        });
    }
    Ok(policies)
}

impl MonarrRuntime {
    async fn project_usenet_quotas_from_engine(
        &self,
        engine: &UsenetEngine,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Value {
        let priorities: std::collections::HashMap<String, u8> = {
            let cfg = self.config.read().await;
            cfg.usenet
                .servers
                .iter()
                .map(|s| (s.name.trim().to_ascii_lowercase(), s.priority))
                .collect()
        };
        let statuses = engine.provider_quota_statuses(now).await;
        let providers: Vec<Value> = statuses
            .into_iter()
            .map(|s| {
                let prio = priorities
                    .get(&s.provider_name.to_ascii_lowercase())
                    .copied()
                    .unwrap_or(0);
                json!({
                    "name": s.provider_name,
                    "provider_name": s.provider_name,
                    "priority": prio,
                    "window": s.window,
                    "limit_bytes": s.limit_bytes,
                    "used_bytes": s.used_bytes,
                    "remaining_bytes": s.remaining_bytes,
                    "exhausted": s.exhausted,
                    "window_start_utc": s.window_start_utc.to_rfc3339(),
                    "next_reset_at_utc": s.next_reset_at_utc.to_rfc3339(),
                    "reset_countdown_secs": s.reset_countdown_secs,
                    "clock_rewound": s.clock_rewound,
                })
            })
            .collect();
        json!({
            "evaluated_at_utc": now.to_rfc3339(),
            "providers": providers,
        })
    }

    fn project_live_schedule_status(
        snap: &monarr_usenet::compat::LiveScheduleStatus,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Value {
        json!({
            "evaluated_at_utc": now.to_rfc3339(),
            "paused": snap.paused,
            "pause_state": snap.pause_state,
            "pause_source": snap.pause_source,
            "manual_paused": snap.manual_paused,
            "scheduled_paused": snap.scheduled_paused,
            "manual_pause_preserved": snap.manual_pause_preserved,
            "dispatch_allowed": !snap.paused,
            "effective_speed_limit_bps": snap.effective_speed_limit_bps,
            "base_speed_limit_bps": snap.base_speed_limit_bps,
            "timed_pause_until_utc": snap.timed_pause_until.map(|t| t.to_rfc3339()),
            "next_transition_at_utc": snap.next_transition_at_utc.map(|t| t.to_rfc3339()),
            "next_transition_countdown_secs": snap.next_transition_countdown_secs,
            "rules": snap.rules,
        })
    }

    pub(super) async fn cp_usenet_native_status(&self) -> Result<Value> {
        self.gate(ModuleId::Usenet)?;
        let engine = self.usenet.native_queue()?;
        let now = chrono::Utc::now();
        let queue_status = engine.status().await;
        let snap = engine.live_schedule_snapshot(now).await;
        let sched_json = Self::project_live_schedule_status(&snap, now);
        let quotas_json = self.project_usenet_quotas_from_engine(engine, now).await;
        Ok(json!({
            "evaluated_at_utc": now.to_rfc3339(),
            "queue": queue_status,
            "paused": sched_json["paused"],
            "pause_state": sched_json["pause_state"],
            "pause_source": sched_json["pause_source"],
            "manual_paused": sched_json["manual_paused"],
            "scheduled_paused": sched_json["scheduled_paused"],
            "manual_pause_preserved": sched_json["manual_pause_preserved"],
            "dispatch_allowed": sched_json["dispatch_allowed"],
            "effective_speed_limit_bps": sched_json["effective_speed_limit_bps"],
            "base_speed_limit_bps": sched_json["base_speed_limit_bps"],
            "next_transition_at_utc": sched_json["next_transition_at_utc"],
            "next_transition_countdown_secs": sched_json["next_transition_countdown_secs"],
            "timed_pause_until_utc": sched_json["timed_pause_until_utc"],
            "providers": quotas_json["providers"],
            "schedule": sched_json,
        }))
    }

    pub(super) async fn cp_usenet_quotas_get(&self) -> Result<Value> {
        self.gate(ModuleId::Usenet)?;
        let engine = self.usenet.native_queue()?;
        Ok(self
            .project_usenet_quotas_from_engine(engine, chrono::Utc::now())
            .await)
    }

    pub(super) async fn cp_usenet_quotas_put(&self, body: Value) -> Result<Value> {
        self.gate(ModuleId::Usenet)?;
        self.ensure_mutations_allowed("usenet_quotas_put").await?;
        let policies = parse_provider_quota_policies(&body)?;
        let engine = self.usenet.native_queue()?;
        let expected = body
            .get("expected")
            .map(parse_provider_quota_policies)
            .transpose()?;
        engine
            .replace_provider_quota_policies(policies, expected)
            .await?;
        self.globe_inputs_cache.invalidate();
        Ok(self
            .project_usenet_quotas_from_engine(engine, chrono::Utc::now())
            .await)
    }

    pub(super) async fn cp_usenet_schedule_get(&self) -> Result<Value> {
        self.gate(ModuleId::Usenet)?;
        let engine = self.usenet.native_queue()?;
        let now = chrono::Utc::now();
        let snap = engine.live_schedule_snapshot(now).await;
        Ok(Self::project_live_schedule_status(&snap, now))
    }

    pub(super) async fn cp_usenet_schedule_put(&self, body: Value) -> Result<Value> {
        self.gate(ModuleId::Usenet)?;
        self.ensure_mutations_allowed("usenet_schedule_put").await?;
        let Some(obj) = body.as_object() else {
            return Err(MonarrError::Parse(
                "usenet schedule payload must be a JSON object".into(),
            ));
        };
        let engine = self.usenet.native_queue()?;
        let now = chrono::Utc::now();
        let existing = engine.live_schedule_snapshot(now).await;
        let base_speed = match obj.get("base_speed_limit_bps") {
            Some(Value::Null) => None,
            Some(v) => {
                let bps = v.as_u64().filter(|&n| n > 0).ok_or_else(|| {
                    MonarrError::Parse(
                        "base_speed_limit_bps must be a positive integer or null".into(),
                    )
                })?;
                Some(bps)
            }
            None => existing.base_speed_limit_bps,
        };
        let rules: Vec<monarr_usenet::compat::RecurringScheduleRule> = match obj.get("rules") {
            Some(v) => serde_json::from_value(v.clone())
                .map_err(|e| MonarrError::Parse(format!("invalid usenet schedule rules: {e}")))?,
            None => existing.rules,
        };
        if rules.len() > MAX_USENET_SCHEDULE_RULES {
            return Err(MonarrError::Parse(format!(
                "usenet schedule cannot exceed {MAX_USENET_SCHEDULE_RULES} rules"
            )));
        }
        let expected = if let Some(prior) = obj.get("expected") {
            let rules = serde_json::from_value(prior["rules"].clone())
                .map_err(|_| MonarrError::Parse("invalid prior schedule".into()))?;
            let speed = match prior.get("base_speed_limit_bps") {
                Some(Value::Null) => None,
                Some(value) if value.is_u64() => value.as_u64(),
                _ => return Err(MonarrError::Parse("invalid prior speed".into())),
            };
            Some((rules, speed))
        } else {
            None
        };
        let snap = engine
            .replace_recurring_schedule(rules, base_speed, now, expected)
            .await?;
        if let Err(err) = self
            .cp_patch_config(json!({
                "usenet": { "speed_limit_bytes_per_second": snap.base_speed_limit_bps }
            }))
            .await
        {
            tracing::warn!(error = %err, "failed persisting usenet speed limit to runtime config overlay");
        }
        {
            let mut cfg = self.config.write().await;
            cfg.usenet.speed_limit_bytes_per_second = snap.base_speed_limit_bps;
        }
        self.globe_inputs_cache.invalidate();
        Ok(Self::project_live_schedule_status(&snap, now))
    }

    pub(super) async fn cp_usenet_pause_set(
        &self,
        paused: bool,
        duration_secs: Option<u64>,
        clear_manual: bool,
    ) -> Result<Value> {
        self.gate(ModuleId::Usenet)?;
        self.ensure_mutations_allowed("usenet_pause_set").await?;
        if paused {
            if let Some(secs) = duration_secs {
                if secs == 0 || secs > MAX_TIMED_PAUSE_SECS {
                    return Err(MonarrError::Parse(format!(
                        "duration_secs must be between 1 and {MAX_TIMED_PAUSE_SECS}"
                    )));
                }
            }
        }
        let engine = self.usenet.native_queue()?;
        let now = chrono::Utc::now();
        let snap = engine
            .set_global_pause(paused, duration_secs, clear_manual, now)
            .await?;
        let pause_until = if snap.manual_paused {
            Some(manual_pause_sentinel_utc())
        } else {
            snap.timed_pause_until
        };
        if let Err(err) = self
            .cp_patch_config(json!({
                "usenet": { "pause_until": pause_until.map(|t| t.to_rfc3339()) }
            }))
            .await
        {
            tracing::warn!(error = %err, "failed persisting usenet pause state to runtime config overlay");
        }
        {
            let mut cfg = self.config.write().await;
            cfg.usenet.pause_until = pause_until;
        }
        self.globe_inputs_cache.invalidate();
        Ok(Self::project_live_schedule_status(&snap, now))
    }

    pub(super) async fn cp_usenet_speed_limit_set(
        &self,
        bytes_per_second: Option<u64>,
    ) -> Result<Value> {
        self.gate(ModuleId::Usenet)?;
        self.ensure_mutations_allowed("usenet_speed_limit_set")
            .await?;
        if bytes_per_second == Some(0) {
            return Err(MonarrError::Parse(
                "bytes_per_second must be positive or null".into(),
            ));
        }
        let engine = self.usenet.native_queue()?;
        let now = chrono::Utc::now();
        let snap = engine.set_base_speed_limit(bytes_per_second, now).await?;
        if let Err(err) = self
            .cp_patch_config(json!({
                "usenet": { "speed_limit_bytes_per_second": snap.base_speed_limit_bps }
            }))
            .await
        {
            tracing::warn!(error = %err, "failed persisting usenet speed limit to runtime config overlay");
        }
        {
            let mut cfg = self.config.write().await;
            cfg.usenet.speed_limit_bytes_per_second = snap.base_speed_limit_bps;
        }
        self.globe_inputs_cache.invalidate();
        Ok(Self::project_live_schedule_status(&snap, now))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDirGuard(std::path::PathBuf);
    impl TempDirGuard {
        fn new(prefix: &str) -> Self {
            let p = std::env::temp_dir().join(format!("{prefix}-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&p).expect("create temp dir");
            Self(p)
        }
    }
    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn test_deps(
        dir: &std::path::Path,
    ) -> (
        Arc<RwLock<monarr_core::config::WebConfig>>,
        Database,
        SecretVault,
        EventBus,
        TransferRouter,
        SharedAdmissionController,
    ) {
        let web = Arc::new(RwLock::new(monarr_core::config::WebConfig::default()));
        let db = Database::open(&dir.join("monarr.db")).expect("open db");
        let (vault, _) = init_persistent_vault(dir, None, None).expect("init vault");
        let events = EventBus::default();
        let router = TransferRouter::new(monarr_core::config::ExternalClientsConfig::default());
        let admission = SharedAdmissionController::new(&ContainerMemoryBudget::detect());
        (web, db, vault, events, router, admission)
    }

    #[tokio::test]
    async fn usenet_module_builds_native_without_servers_and_rejects_legacy_jobs() {
        let tmp = TempDirGuard::new("monarr-usenet-module");
        let (web, db, vault, events, router, admission) = test_deps(&tmp.0);
        let cfg = UsenetConfig {
            download_dir: tmp.0.join("usenet"),
            ..Default::default()
        };

        let module = UsenetModule::build(&cfg, &web, &db, &vault, &events, &router, &admission)
            .expect("native-only config should build");
        assert!(module.native_queue().is_ok());

        let status = module.status().await;
        assert_eq!(status["external_instances"], json!([]));
        assert!(status["native"].is_object());

        let err = module
            .job("sabnzbd", "job-1", None)
            .await
            .expect_err("legacy instance job must fail");
        assert!(matches!(err, MonarrError::NotFound(_)), "{err:?}");
    }

    #[tokio::test]
    async fn usenet_module_refuses_non_native_default_instance() {
        let tmp = TempDirGuard::new("monarr-usenet-non-native-default");
        let (web, db, vault, events, router, admission) = test_deps(&tmp.0);
        let cfg = UsenetConfig {
            download_dir: tmp.0.join("usenet"),
            default_instance: Some("sabnzbd".to_string()),
            ..Default::default()
        };

        let err = UsenetModule::build(&cfg, &web, &db, &vault, &events, &router, &admission)
            .err()
            .expect("non-native default_instance must be refused");
        assert!(matches!(err, MonarrError::Config(_)), "{err:?}");
    }

    #[tokio::test]
    async fn usenet_module_native_job_controls_pause_resume_and_rejects_invalid_edits() {
        use monarr_core::{
            AddTransferRequest, TransferBackend, TransferSource, UsenetJobEdit, UsenetJobOperation,
        };

        const TEST_NZB: &str = r#"<nzb><file subject="part-1" poster="fixture"><groups><group>alt.test</group></groups><segments><segment bytes="9" number="1">1@fixture</segment></segments></file></nzb>"#;

        let tmp = TempDirGuard::new("monarr-usenet-module-job");
        let (web, db, vault, events, router, admission) = test_deps(&tmp.0);
        let cfg = UsenetConfig {
            download_dir: tmp.0.join("usenet"),
            ..Default::default()
        };

        let module = UsenetModule::build(&cfg, &web, &db, &vault, &events, &router, &admission)
            .expect("native-only config should build");
        let engine = module.native_queue().expect("native queue");

        let mut req = AddTransferRequest::from_source(TransferSource::NzbBytes(
            TEST_NZB.as_bytes().to_owned(),
        ));
        req.paused = true;
        let info = engine.add_transfer(req).await.expect("add paused transfer");
        let hash = &info.info_hash;

        let initial = module
            .job("usenet", hash, None)
            .await
            .expect("read initial job");
        assert_eq!(initial["generation"], json!(info.added_at));
        assert_eq!(initial["schedule"]["state"], "paused");
        assert_eq!(initial["actions"], json!(["schedule", "resume"]));

        let remote_err = module
            .job(
                "usenet",
                hash,
                Some(UsenetJobEdit {
                    generation: info.added_at,
                    remote_id: Some("ext-1".into()),
                    operation: UsenetJobOperation::Resume,
                }),
            )
            .await
            .expect_err("remote_id must be rejected");
        assert!(
            matches!(remote_err, MonarrError::Policy(_)),
            "{remote_err:?}"
        );

        let wrong_pause = module
            .job(
                "usenet",
                hash,
                Some(UsenetJobEdit {
                    generation: info.added_at,
                    remote_id: None,
                    operation: UsenetJobOperation::Pause,
                }),
            )
            .await
            .expect_err("pause on paused job must be rejected");
        assert!(
            matches!(wrong_pause, MonarrError::Policy(_)),
            "{wrong_pause:?}"
        );

        let unsupported = module
            .job(
                "usenet",
                hash,
                Some(UsenetJobEdit {
                    generation: info.added_at,
                    remote_id: None,
                    operation: UsenetJobOperation::Priority { value: 1 },
                }),
            )
            .await
            .expect_err("unsupported operation must be rejected");
        assert!(
            matches!(unsupported, MonarrError::Policy(_)),
            "{unsupported:?}"
        );

        let stale = module
            .job(
                "usenet",
                hash,
                Some(UsenetJobEdit {
                    generation: info.added_at - chrono::Duration::seconds(1),
                    remote_id: None,
                    operation: UsenetJobOperation::Resume,
                }),
            )
            .await
            .expect_err("stale generation must be rejected");
        assert!(matches!(stale, MonarrError::NotFound(_)), "{stale:?}");

        let resumed = module
            .job(
                "usenet",
                hash,
                Some(UsenetJobEdit {
                    generation: info.added_at,
                    remote_id: None,
                    operation: UsenetJobOperation::Resume,
                }),
            )
            .await
            .expect("resume paused job");
        assert_eq!(resumed["schedule"]["state"], "queued");
        assert_eq!(resumed["actions"], json!(["schedule", "pause"]));

        let wrong_resume = module
            .job(
                "usenet",
                hash,
                Some(UsenetJobEdit {
                    generation: info.added_at,
                    remote_id: None,
                    operation: UsenetJobOperation::Resume,
                }),
            )
            .await
            .expect_err("resume on queued job must be rejected");
        assert!(
            matches!(wrong_resume, MonarrError::Policy(_)),
            "{wrong_resume:?}"
        );

        let paused = module
            .job(
                "usenet",
                hash,
                Some(UsenetJobEdit {
                    generation: info.added_at,
                    remote_id: None,
                    operation: UsenetJobOperation::Pause,
                }),
            )
            .await
            .expect("pause queued job");
        assert_eq!(paused["schedule"]["state"], "paused");
        assert_eq!(paused["actions"], json!(["schedule", "resume"]));
    }

    #[tokio::test]
    async fn usenet_module_rejects_unresolved_or_malformed_nntp_credentials_and_binds_archive_vault(
    ) {
        use monarr_core::config::NntpServerConfig;
        use monarr_usenet::ArchivePasswords;

        let tmp = TempDirGuard::new("monarr-usenet-creds-vault");
        let (web, db, vault, events, router, admission) = test_deps(&tmp.0);

        let bad_cases = [
            (Some("user"), None),
            (None, Some("secret")),
            (Some(""), Some("secret")),
            (Some("${secret:nntp.user}"), Some("secret")),
            (Some("[REDACTED]"), Some("secret")),
            (Some("user\r\nQUIT"), Some("secret")),
            (Some("user"), Some("")),
            (Some("user"), Some("${secret:nntp.pass}")),
            (Some("user"), Some("[REDACTED]")),
            (Some("user"), Some("pass\nBODY")),
            (Some("user"), Some("pass\0nil")),
        ];
        for (user, pass) in bad_cases {
            let mut cfg = UsenetConfig {
                download_dir: tmp.0.join("usenet"),
                ..Default::default()
            };
            cfg.servers.push(NntpServerConfig {
                name: "primary".into(),
                host: "127.0.0.1".into(),
                port: 563,
                use_tls: true,
                username: user.map(ToString::to_string),
                password: pass.map(|p| SecretString::new(p.to_string())),
                connections: 1,
                priority: 0,
            });
            let err = UsenetModule::build(&cfg, &web, &db, &vault, &events, &router, &admission)
                .err()
                .expect("invalid credentials must be refused");
            assert!(
                matches!(err, MonarrError::Config(_)),
                "{user:?}/{pass:?}: {err:?}"
            );
        }

        // ArchiveVault rejects invalid job IDs and opens valid sealed AES-256-GCM slots.
        let archive_vault = ArchiveVault {
            db: db.clone(),
            vault: vault.clone(),
        };
        for bad_id in ["", "../escape", "UPPERCASE", "short"] {
            let err = archive_vault
                .for_native_job(bad_id)
                .await
                .expect_err("unsafe archive job id must fail closed");
            assert!(matches!(err, MonarrError::Policy(_)), "{bad_id}: {err:?}");
        }
        let valid_id = "a".repeat(40);
        assert!(archive_vault
            .for_native_job(&valid_id)
            .await
            .unwrap()
            .is_none());
        let slot = format!("usenet.archive.{valid_id}");
        let (ct, nonce) = vault.seal(&slot, "archive-secret-42").expect("seal");
        db.upsert_vault_secret(&slot, &ct, &nonce, "archive", "hint")
            .await
            .expect("store vault secret");
        let opened = archive_vault
            .for_native_job(&valid_id)
            .await
            .expect("open vault secret")
            .expect("secret present");
        assert_eq!(opened.expose_secret(), "archive-secret-42");
    }

    #[tokio::test]
    async fn usenet_module_sabnzbd_and_nzbget_compat_roundtrip_and_survive_two_restarts() {
        use monarr_core::{
            config::{UsenetCompatConfig, UsenetQueueDriver},
            UsenetDuplicateMode, UsenetDuplicatePolicy, UsenetQueueCommand as Cmd,
            UsenetQueueFilters, UsenetQueueMove, UsenetSabDestination, UsenetSabSort,
        };

        let tmp = TempDirGuard::new("monarr-usenet-compat-restarts");
        let (web, db, vault, events, router, admission) = test_deps(&tmp.0);
        let cfg = UsenetConfig {
            download_dir: tmp.0.join("usenet"),
            ..Default::default()
        };

        let sab_scope = UsenetCompatConfig {
            enabled: true,
            writable: true,
            api_key: Some("sab-key".into()),
            categories: vec!["tv".into()],
            ..Default::default()
        };
        let nzbget_scope = UsenetCompatConfig {
            enabled: true,
            writable: true,
            api_key: Some("nzbget-key".into()),
            categories: vec!["movies".into()],
            ..Default::default()
        };
        let readonly_scope = UsenetCompatConfig {
            writable: false,
            ..sab_scope.clone()
        };

        let make_doc = |label: &str, size: usize, mid: &str| -> Vec<u8> {
            format!(
                r#"<nzb><file subject="{label}" poster="fixture"><groups><group>alt.test</group></groups><segments><segment bytes="{size}" number="1">{mid}</segment></segments></file></nzb>"#
            )
            .into_bytes()
        };

        let (sab_a, sab_b, nzb_1, nzb_2) = {
            let module = UsenetModule::build(&cfg, &web, &db, &vault, &events, &router, &admission)
                .expect("build module 1");
            let engine = module.native_queue().expect("native queue");

            // Read-only scope must reject mutating compat commands.
            let ro_err = engine
                .queue_command(
                    UsenetQueueDriver::Sabnzbd,
                    Cmd::AppendSab {
                        bytes: make_doc("ro-denied", 10, "ro@test"),
                        category: "tv".into(),
                        paused: true,
                        priority: 0,
                    },
                    &readonly_scope,
                )
                .await
                .expect_err("read-only scope must reject append");
            assert!(matches!(ro_err, MonarrError::Policy(_)));

            // SABnzbd uploads in "tv" category + priority + switch + sort.
            let r_a = engine
                .queue_command(
                    UsenetQueueDriver::Sabnzbd,
                    Cmd::AppendSab {
                        bytes: make_doc("sab-alpha", 40, "sa@test"),
                        category: "tv".into(),
                        paused: true,
                        priority: 0,
                    },
                    &sab_scope,
                )
                .await
                .unwrap();
            let sab_a: i32 = r_a["nzo_ids"][0]
                .as_str()
                .unwrap()
                .strip_prefix("SABnzbd_nzo_")
                .unwrap()
                .parse()
                .unwrap();

            let r_b = engine
                .queue_command(
                    UsenetQueueDriver::Sabnzbd,
                    Cmd::AppendSab {
                        bytes: make_doc("sab-beta", 12, "sb@test"),
                        category: "tv".into(),
                        paused: true,
                        priority: 0,
                    },
                    &sab_scope,
                )
                .await
                .unwrap();
            let sab_b: i32 = r_b["nzo_ids"][0]
                .as_str()
                .unwrap()
                .strip_prefix("SABnzbd_nzo_")
                .unwrap()
                .parse()
                .unwrap();

            assert_eq!(
                engine
                    .queue_command(
                        UsenetQueueDriver::Sabnzbd,
                        Cmd::SabSwitch {
                            id: sab_b,
                            destination: UsenetSabDestination::Index(0),
                        },
                        &sab_scope,
                    )
                    .await
                    .unwrap()["result"]["position"],
                0
            );
            assert_eq!(
                engine
                    .queue_command(
                        UsenetQueueDriver::Sabnzbd,
                        Cmd::SabPriority {
                            id: sab_a,
                            priority: 1,
                        },
                        &sab_scope,
                    )
                    .await
                    .unwrap()["position"],
                0
            );
            assert_eq!(
                engine
                    .queue_command(
                        UsenetQueueDriver::Sabnzbd,
                        Cmd::SabSort {
                            field: UsenetSabSort::Size,
                            descending: false,
                        },
                        &sab_scope,
                    )
                    .await
                    .unwrap()["status"],
                true
            );

            // NZBGet uploads in "movies" category (isolated from SAB "tv") + priority + move.
            let n1 = engine
                .queue_command(
                    UsenetQueueDriver::Nzbget,
                    Cmd::Append {
                        bytes: make_doc("nzb-one", 20, "n1@test"),
                        category: "movies".into(),
                        paused: true,
                        marker: None,
                        verified_handoff: false,
                        duplicate: Some(UsenetDuplicatePolicy {
                            name: "Film One".into(),
                            key: "film=1".into(),
                            score: 10,
                            mode: UsenetDuplicateMode::Score,
                            initial_priority: None,
                            initial_top: false,
                        }),
                    },
                    &nzbget_scope,
                )
                .await
                .unwrap()["result"]
                .as_i64()
                .unwrap() as i32;
            let n2 = engine
                .queue_command(
                    UsenetQueueDriver::Nzbget,
                    Cmd::Append {
                        bytes: make_doc("nzb-two", 30, "n2@test"),
                        category: "movies".into(),
                        paused: true,
                        marker: None,
                        verified_handoff: false,
                        duplicate: Some(UsenetDuplicatePolicy {
                            name: "Film Two".into(),
                            key: "film=2".into(),
                            score: 20,
                            mode: UsenetDuplicateMode::Score,
                            initial_priority: None,
                            initial_top: false,
                        }),
                    },
                    &nzbget_scope,
                )
                .await
                .unwrap()["result"]
                .as_i64()
                .unwrap() as i32;
            assert_eq!(
                engine
                    .queue_command(
                        UsenetQueueDriver::Nzbget,
                        Cmd::GroupSetPriority {
                            id: n2,
                            priority: 50,
                        },
                        &nzbget_scope,
                    )
                    .await
                    .unwrap()["result"],
                true
            );
            assert_eq!(
                engine
                    .queue_command(
                        UsenetQueueDriver::Nzbget,
                        Cmd::MoveGroups {
                            ids: vec![n2],
                            movement: UsenetQueueMove::Top,
                        },
                        &nzbget_scope,
                    )
                    .await
                    .unwrap()["result"],
                true
            );
            (sab_a, sab_b, n1, n2)
        };

        // Two full UsenetModule restarts preserve both SABnzbd and NZBGet queues,
        // category isolation, ranks, and positions without mutations.
        for _restart in 0..2 {
            let module = UsenetModule::build(&cfg, &web, &db, &vault, &events, &router, &admission)
                .expect("rebuild module");
            let engine = module.native_queue().expect("native queue");

            let sab_list = engine
                .queue_command(
                    UsenetQueueDriver::Sabnzbd,
                    Cmd::List {
                        history: false,
                        start: 0,
                        limit: 20,
                        filters: UsenetQueueFilters::default(),
                    },
                    &sab_scope,
                )
                .await
                .unwrap();
            let sab_slots = sab_list["queue"]["slots"].as_array().unwrap();
            assert_eq!(sab_slots.len(), 2);
            assert_eq!(sab_slots[0]["nzo_id"], format!("SABnzbd_nzo_{sab_a}"));
            assert_eq!(sab_slots[1]["nzo_id"], format!("SABnzbd_nzo_{sab_b}"));

            let nzb_list = engine
                .queue_command(
                    UsenetQueueDriver::Nzbget,
                    Cmd::List {
                        history: false,
                        start: 0,
                        limit: 20,
                        filters: UsenetQueueFilters::default(),
                    },
                    &nzbget_scope,
                )
                .await
                .unwrap();
            let nzb_groups = nzb_list["result"].as_array().unwrap();
            assert_eq!(nzb_groups.len(), 2);
            assert_eq!(nzb_groups[0]["NZBID"], nzb_2);
            assert_eq!(nzb_groups[0]["MaxPriority"], 50);
            assert_eq!(nzb_groups[1]["NZBID"], nzb_1);
        }
    }
}
