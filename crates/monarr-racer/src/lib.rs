pub mod actions;
#[cfg(test)]
mod admission_tests;
pub mod definitions;
pub mod filters;
pub mod irc;
pub mod irc_resolve;
pub mod store;

pub use actions::{
    is_strict_whitelist_tracker_key, redact_racer_preview_text, render_allowlisted_template,
    ActionExecutionDeps, ActionExecutor, ActionJob, ActionPipeline, RacerActionSpec,
    RacerCrossSeedRequest, RacerCrossSeedSink, RacerFreeSpaceProvider, RacerNotificationSink,
    RacerPolicyCheckRequest, RacerReservationDecision, RacerReservationGate,
    RacerReservationRequest, RacerRuntimePolicy, RacerWebhookDispatch, StoreReservationGate,
    ACTION_CONCURRENCY_MAX, ACTION_QUEUE_CAP, MAX_WEBHOOK_PAYLOAD_BYTES,
};
pub use definitions::{
    compile_bounded_regex, enrich_announce_metadata, extract_torrent_id,
    is_non_release_irc_message, is_non_torrent_url, parse_announce_body,
    parse_announce_for_network, parse_announce_for_network_with_def, parse_btn_announce,
    parse_ptp_announce, parse_size_to_bytes, parse_with_compiled_definition, shared_definitions,
    strip_irc_formatting, url_contains_sensitive_params, AnnounceMetadata, AnnounceParseMode,
    AnnouncePatternDef, BtnAnnounceMetadata, BtnMultiLineAssembler, CompiledDefinition,
    CompiledPattern, DefinitionRegistry, DefinitionSummary, IrcAnnounce, IrcIndexerDefinition,
    MultiLineAssembler, ParsedAnnounce, TrackerSafetyProfile,
};
pub use filters::{
    compile_filters, evaluate_compiled_filters, evaluate_filters, matches_btn_extended_filter,
    AutobrrFilterConfig, BtnExtendedFilter, CompiledFilter, CompiledFilterMatch,
    DuplicateAnnounceCache, FilterMatch, FilterRateLimiter, FilterRejection, FilterTestResult,
    MAX_COMPILED_FILTERS,
};
pub use irc::{
    is_announce_sender_allowed, is_blocked_btn_autojoin_channel, is_blocked_btn_reply_target,
    is_forbidden_irc_invite, is_invalid_irc_target, jittered_backoff, message_mentions_nick,
    parse_channel_and_key, parse_ctcp, parse_irc_invite, parse_irc_privmsg, run_irc_network,
    AuthorizedIrcOutbound, ChannelHistoryRing, ChannelTranscriptLine, EmailBridgeReplyProof,
    IrcHost, IrcNickGuard, NetworkTelemetry, OutboundAuditEntry, RacerNetworkSupervisor,
    SaslMechanism, SupervisedNetworkSpec,
};
pub use irc_resolve::{
    canonical_tracker_domain, normalize_tracker_key, AnnounceSecretCache, BtnTorrentIdResolverSlot,
    InMemorySecretProvider, RacerAnnounceResolver, StagedDownloadSpec, TrackerSecretProvider,
    VaultSecretProvider, ANNOUNCE_SECRET_CACHE_CAP, ANNOUNCE_SECRET_TTL,
};
pub use store::{
    generate_announce_id, is_owned_generated_network_secret_key, validate_action_upsert,
    validate_network_upsert, ActionDedupReceipt, ActionExecutionSummary, ActionRateHit,
    RacerActionRow, RacerActionUpsert, RacerAnnounceQuery, RacerAnnounceRow, RacerAnnounceStats,
    RacerNetworkRow, RacerNetworkUpsert, RacerStore, SharedReleaseReservation,
    DEFAULT_ACTION_DEDUP_WINDOW_SECS, KV_RACER_ACTION_DEDUP_PREFIX, KV_RACER_ACTION_HOURLY_PREFIX,
    KV_RACER_LISTEN_ONLY, KV_RACER_SHARED_RESERVATIONS, MAX_ACTION_DEDUP_RECEIPTS,
    MAX_RACER_ANNOUNCES_QUERY_LIMIT, MAX_RACER_ANNOUNCES_ROWS, MAX_SHARED_RESERVATIONS,
};

use async_trait::async_trait;
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use monarr_core::config::{RacerConfig, RacerFilterConfig};
use monarr_core::{
    redact_url_secrets, EventBus, IrcAnnounceLocator, Module, ModuleId, MonarrError, MonarrEvent,
    Result, SecretString,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, Notify};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

const RECENT_ANNOUNCE_CAP: usize = 50;
const OUTBOUND_AUDIT_CAP: usize = 50;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ObservedAnnounce {
    pub tracker: String,
    pub title: String,
    pub download_url: String,
    pub size_bytes: u64,
    pub is_freeleech: bool,
    pub at: DateTime<Utc>,
}

type RecentAuthorizedSends = Arc<Mutex<VecDeque<(DateTime<Utc>, String, String, String)>>>;

pub type RacerExtraTaskFn = Arc<
    dyn Fn(
            CancellationToken,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'static>>
        + Send
        + Sync,
>;

#[derive(Clone)]
pub struct RacerEngine {
    cfg: RacerConfig,
    listen_only: Arc<AtomicBool>,
    filters: Arc<std::sync::RwLock<Vec<RacerFilterConfig>>>,
    compiled_filters: Arc<std::sync::RwLock<Vec<CompiledFilter>>>,
    /// Why no filter list is usable. While set, nothing matches: an empty list means catalog
    /// mode, so a list that failed to load must never look empty.
    filter_error: Arc<std::sync::RwLock<Option<String>>>,
    /// Set while TOML filters could not be saved, so an empty store is not taken as catalog mode.
    toml_filters_unsaved: Arc<AtomicBool>,
    actions_by_filter: Arc<std::sync::RwLock<HashMap<String, Vec<RacerActionRow>>>>,
    secret_cache: Arc<AnnounceSecretCache>,
    store: Arc<std::sync::RwLock<Option<Arc<RacerStore>>>>,
    action_pipeline: Arc<std::sync::RwLock<Option<ActionPipeline>>>,
    action_deps: Arc<std::sync::RwLock<Option<ActionExecutionDeps>>>,
    supervisor: Arc<std::sync::RwLock<Option<Arc<RacerNetworkSupervisor>>>>,
    extra_tasks: Arc<std::sync::RwLock<Vec<RacerExtraTaskFn>>>,
    events: EventBus,
    rate_limiter: Arc<Mutex<FilterRateLimiter>>,
    dup_cache: Arc<Mutex<DuplicateAnnounceCache>>,
    dedup_restored: Arc<tokio::sync::Mutex<bool>>,
    invite_history: Arc<Mutex<HashMap<String, VecDeque<DateTime<Utc>>>>>,
    mention_history: Arc<Mutex<HashMap<String, VecDeque<DateTime<Utc>>>>>,
    outbound_txs: Arc<Mutex<HashMap<String, mpsc::Sender<AuthorizedIrcOutbound>>>>,
    telemetry: Arc<Mutex<HashMap<String, NetworkTelemetry>>>,
    recent_announces: Arc<Mutex<VecDeque<ObservedAnnounce>>>,
    kill_switched: Arc<AtomicBool>,
    kill_switch_reason: Arc<Mutex<Option<String>>>,
    network_kill_switches: Arc<Mutex<HashMap<String, String>>>,
    disconnect_notify: Arc<Notify>,
    outbound_audit: Arc<Mutex<VecDeque<OutboundAuditEntry>>>,
    outbound_messages_sent: Arc<AtomicU64>,
    recent_authorized_sends: RecentAuthorizedSends,
    channel_transcripts: Arc<Mutex<HashMap<String, VecDeque<ChannelTranscriptLine>>>>,
}

impl RacerEngine {
    pub fn new(cfg: RacerConfig, events: EventBus) -> Self {
        let mut init_tel = HashMap::new();
        for net in &cfg.irc_networks {
            init_tel.insert(
                net.name.clone(),
                NetworkTelemetry {
                    name: net.name.clone(),
                    network_id: None,
                    connected: false,
                    tracker_preset: net
                        .tracker_preset
                        .clone()
                        .unwrap_or_else(|| "generic".into()),
                    server: net.server.clone(),
                    port: net.port,
                    nick: net.nick.clone(),
                    join_on_invite_only: net.join_on_invite_only,
                    configured_channels: net.channels.clone(),
                    ..Default::default()
                },
            );
        }
        let init_filters = cfg.filters.clone();
        let autobrr_filters: Vec<AutobrrFilterConfig> =
            init_filters.iter().map(AutobrrFilterConfig::from).collect();
        let (compiled, filter_error) = match compile_filters(&autobrr_filters) {
            Ok(compiled) => (compiled, None),
            Err(e) => {
                error!(error = %e, "racer filters are unusable; matching nothing");
                (Vec::new(), Some(e.to_string()))
            }
        };
        let listen_only = Arc::new(AtomicBool::new(cfg.listen_only));
        Self {
            cfg,
            listen_only,
            filters: Arc::new(std::sync::RwLock::new(init_filters)),
            compiled_filters: Arc::new(std::sync::RwLock::new(compiled)),
            filter_error: Arc::new(std::sync::RwLock::new(filter_error)),
            toml_filters_unsaved: Arc::new(AtomicBool::new(false)),
            actions_by_filter: Arc::new(std::sync::RwLock::new(HashMap::new())),
            secret_cache: Arc::new(AnnounceSecretCache::new()),
            store: Arc::new(std::sync::RwLock::new(None)),
            action_pipeline: Arc::new(std::sync::RwLock::new(None)),
            action_deps: Arc::new(std::sync::RwLock::new(None)),
            supervisor: Arc::new(std::sync::RwLock::new(None)),
            extra_tasks: Arc::new(std::sync::RwLock::new(Vec::new())),
            events,
            rate_limiter: Arc::new(Mutex::new(FilterRateLimiter::new())),
            dup_cache: Arc::new(Mutex::new(DuplicateAnnounceCache::new())),
            dedup_restored: Arc::new(tokio::sync::Mutex::new(false)),
            invite_history: Arc::new(Mutex::new(HashMap::new())),
            mention_history: Arc::new(Mutex::new(HashMap::new())),
            outbound_txs: Arc::new(Mutex::new(HashMap::new())),
            telemetry: Arc::new(Mutex::new(init_tel)),
            recent_announces: Arc::new(Mutex::new(VecDeque::with_capacity(RECENT_ANNOUNCE_CAP))),
            kill_switched: Arc::new(AtomicBool::new(false)),
            kill_switch_reason: Arc::new(Mutex::new(None)),
            network_kill_switches: Arc::new(Mutex::new(HashMap::new())),
            disconnect_notify: Arc::new(Notify::new()),
            outbound_audit: Arc::new(Mutex::new(VecDeque::with_capacity(OUTBOUND_AUDIT_CAP))),
            outbound_messages_sent: Arc::new(AtomicU64::new(0)),
            recent_authorized_sends: Arc::new(Mutex::new(VecDeque::new())),
            channel_transcripts: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn secret_cache(&self) -> &Arc<AnnounceSecretCache> {
        &self.secret_cache
    }

    pub fn attach_store(&self, store: Arc<RacerStore>) {
        if let Ok(mut guard) = self.store.write() {
            *guard = Some(store);
        }
    }

    pub fn attach_action_pipeline(&self, pipeline: ActionPipeline) {
        if let Ok(mut guard) = self.action_pipeline.write() {
            *guard = Some(pipeline);
        }
    }

    pub fn detach_action_pipeline(&self) {
        if let Ok(mut guard) = self.action_pipeline.write() {
            *guard = None;
        }
    }

    pub fn set_action_deps(&self, deps: ActionExecutionDeps) {
        if let Ok(mut guard) = self.action_deps.write() {
            *guard = Some(deps);
        }
    }

    pub fn attach_supervisor(&self, supervisor: Arc<RacerNetworkSupervisor>) {
        if let Ok(mut guard) = self.supervisor.write() {
            *guard = Some(supervisor);
        }
    }

    pub fn attach_extra_task(&self, task_fn: RacerExtraTaskFn) {
        if let Ok(mut guard) = self.extra_tasks.write() {
            guard.push(task_fn);
        }
    }

    pub fn start_action_pipeline(&self, deps: ActionExecutionDeps, cancel: CancellationToken) {
        let pipe = ActionPipeline::spawn(deps, cancel);
        self.attach_action_pipeline(pipe);
    }

    pub fn is_listen_only(&self) -> bool {
        self.listen_only.load(Ordering::SeqCst)
    }

    pub fn set_listen_only(&self, listen_only: bool) {
        self.listen_only.store(listen_only, Ordering::SeqCst);
    }

    pub fn is_kill_switched(&self) -> bool {
        self.kill_switched.load(Ordering::SeqCst)
    }

    pub fn is_network_kill_switched(&self, network: &str) -> bool {
        let key = network.to_ascii_lowercase();
        self.network_kill_switches
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&key)
    }

    fn network_kill_switch_reason(&self, network: &str) -> Option<String> {
        let key = network.to_ascii_lowercase();
        self.network_kill_switches
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
            .cloned()
    }

    pub fn clear_network_kill_switch_flag(&self, network: &str) {
        let key = network.to_ascii_lowercase();
        self.network_kill_switches
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&key);
    }

    fn find_telemetry_mut<'a>(
        tel: &'a mut HashMap<String, NetworkTelemetry>,
        network: &str,
    ) -> Option<&'a mut NetworkTelemetry> {
        if tel.contains_key(network) {
            return tel.get_mut(network);
        }
        let target_key = tel
            .iter()
            .find(|(k, t)| k.eq_ignore_ascii_case(network) || t.name.eq_ignore_ascii_case(network))
            .map(|(k, _)| k.clone())?;
        tel.get_mut(&target_key)
    }

    pub fn register_network(&self, spec: &SupervisedNetworkSpec) {
        let mut tel = self.telemetry.lock().unwrap_or_else(|e| e.into_inner());
        let preset = spec
            .config
            .tracker_preset
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| {
                if !spec.definition_id.trim().is_empty() {
                    spec.definition_id.clone()
                } else {
                    "generic".to_string()
                }
            });
        let network_id = (!spec.network_id.trim().is_empty()).then(|| spec.network_id.clone());
        if let Some(existing) = Self::find_telemetry_mut(&mut tel, &spec.config.name) {
            existing.name = spec.config.name.clone();
            existing.network_id = network_id;
            existing.tracker_preset = preset;
            existing.server = spec.config.server.clone();
            existing.port = spec.config.port;
            existing.nick = spec.config.nick.clone();
            existing.join_on_invite_only = spec.config.join_on_invite_only;
            existing.configured_channels = spec.config.channels.clone();
        } else {
            tel.insert(
                spec.config.name.clone(),
                NetworkTelemetry {
                    name: spec.config.name.clone(),
                    network_id,
                    connected: false,
                    tracker_preset: preset,
                    server: spec.config.server.clone(),
                    port: spec.config.port,
                    nick: spec.config.nick.clone(),
                    join_on_invite_only: spec.config.join_on_invite_only,
                    configured_channels: spec.config.channels.clone(),
                    ..Default::default()
                },
            );
        }
    }

    pub fn unregister_network(&self, network_name: &str) {
        if self
            .cfg
            .irc_networks
            .iter()
            .any(|n| n.name.eq_ignore_ascii_case(network_name))
        {
            return;
        }
        let mut tel = self.telemetry.lock().unwrap_or_else(|e| e.into_inner());
        tel.retain(|k, t| {
            !k.eq_ignore_ascii_case(network_name) && !t.name.eq_ignore_ascii_case(network_name)
        });
    }

    /// Scopes an outbound-proof violation or policy disconnect strictly to `network`
    /// without tripping the global `kill_switched` circuit across all other IRC networks.
    pub fn trigger_network_disconnect(&self, network: &str, reason: impl Into<String>) {
        let reason_str = reason.into();
        error!(
            network = %network,
            reason = %reason_str,
            "PER-NETWORK IRC KILL-SWITCH TRIGGERED: disconnecting network immediately"
        );
        {
            let mut nks = self
                .network_kill_switches
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            nks.entry(network.to_ascii_lowercase())
                .or_insert_with(|| reason_str.clone());
        }
        {
            let mut txs = self.outbound_txs.lock().unwrap_or_else(|e| e.into_inner());
            txs.retain(|k, _| !k.eq_ignore_ascii_case(network));
        }
        {
            let mut tel = self.telemetry.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(t) = Self::find_telemetry_mut(&mut tel, network) {
                t.connected = false;
                t.joined_channels.clear();
                t.last_error = Some(reason_str.clone());
            }
        }
        self.record_channel_line(
            network,
            "#kill-switch",
            ChannelTranscriptLine {
                at: Utc::now(),
                kind: "kill_switch".to_string(),
                sender: "GUARD".to_string(),
                text: reason_str,
                is_self: false,
                authorized_email_uid: None,
            },
        );
        self.disconnect_notify.notify_waiters();
    }

    pub fn set_filters(&self, filters: Vec<RacerFilterConfig>) {
        // A list that does not compile is reported by `hold_filters`.
        let _ = self.set_autobrr_filters(filters.iter().map(AutobrrFilterConfig::from).collect());
    }

    pub fn set_autobrr_filters(&self, filters: Vec<AutobrrFilterConfig>) -> Result<()> {
        let compiled = compile_filters(&filters).inspect_err(|e| self.hold_filters(e))?;
        *self
            .compiled_filters
            .write()
            .unwrap_or_else(|e| e.into_inner()) = compiled;
        *self.filters.write().unwrap_or_else(|e| e.into_inner()) = filters
            .iter()
            .filter_map(|f| serde_json::from_value(serde_json::to_value(f).ok()?).ok())
            .collect();
        *self.filter_error.write().unwrap_or_else(|e| e.into_inner()) = None;
        Ok(())
    }

    /// Match nothing until a filter list loads again.
    fn hold_filters(&self, reason: &MonarrError) {
        error!(error = %reason, "racer filters are unusable; matching nothing");
        *self.filter_error.write().unwrap_or_else(|e| e.into_inner()) = Some(reason.to_string());
    }

    /// Keep the engine held while its TOML filters are missing from an otherwise empty store.
    pub fn hold_unsaved_toml_filters(&self, reason: &MonarrError) {
        self.toml_filters_unsaved.store(true, Ordering::SeqCst);
        self.hold_filters(reason);
    }

    pub fn filter_error(&self) -> Option<String> {
        self.filter_error
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn set_filter_actions(&self, actions: HashMap<String, Vec<RacerActionRow>>) {
        if let Ok(mut guard) = self.actions_by_filter.write() {
            *guard = actions;
        }
    }

    pub async fn reload_from_store(&self) -> Result<()> {
        let store = self
            .store
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or_else(|| MonarrError::Config("RacerStore not attached".into()))?;
        let (listen_only, filters, actions) = self
            .load_from_store(&store)
            .await
            .inspect_err(|e| self.hold_filters(e))?;
        self.set_listen_only(listen_only);
        self.set_filter_actions(actions);
        self.set_autobrr_filters(filters)?;

        self.restore_dedup_history().await?;
        Ok(())
    }

    #[allow(clippy::type_complexity)]
    async fn load_from_store(
        &self,
        store: &RacerStore,
    ) -> Result<(
        bool,
        Vec<AutobrrFilterConfig>,
        HashMap<String, Vec<RacerActionRow>>,
    )> {
        let listen_only = store.get_listen_only(self.cfg.listen_only).await?;
        let rows = store.list_filters().await?;
        if rows.is_empty() && self.toml_filters_unsaved.load(Ordering::SeqCst) {
            return Err(MonarrError::Config(
                "the configured TOML filters could not be imported".into(),
            ));
        }
        let mut filters = Vec::with_capacity(rows.len());
        for row in rows {
            // An array would deserialize as a filter without any criteria.
            if !row.filter_json.is_object() {
                return Err(MonarrError::Parse(format!(
                    "invalid filter {}: stored settings are not an object",
                    row.id
                )));
            }
            let mut cfg: AutobrrFilterConfig = serde_json::from_value(row.filter_json)
                .map_err(|e| MonarrError::Parse(format!("invalid filter {}: {e}", row.id)))?;
            cfg.id = Some(row.id);
            cfg.name = row.name;
            cfg.enabled = row.enabled;
            cfg.priority = row.priority;
            filters.push(cfg);
        }
        let mut actions: HashMap<String, Vec<RacerActionRow>> = HashMap::new();
        for act in store.list_actions(None).await? {
            actions.entry(act.filter_id.clone()).or_default().push(act);
        }
        Ok((listen_only, filters, actions))
    }

    /// Restore bounded duplicate-detection history from stored accepted matched
    /// announcements using their actual recorded `created_at` timestamps without
    /// clearing the live in-memory duplicate cache or overwriting newer live entries.
    pub async fn restore_dedup_history(&self) -> Result<usize> {
        let mut restored_flag = self.dedup_restored.lock().await;
        if *restored_flag {
            return Ok(0);
        }

        let store = self
            .store
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or_else(|| MonarrError::Config("RacerStore not attached".into()))?;

        let (max_dedup_hours, max_rate_hours) = {
            let guard = self
                .compiled_filters
                .read()
                .unwrap_or_else(|e| e.into_inner());
            let dedup_h = guard.iter().filter_map(|f| f.cfg.dedup_window_hours).max();
            let rate_h = guard
                .iter()
                .filter_map(|f| {
                    if f.cfg.max_downloads_per_week.is_some() {
                        Some(7 * 24u32)
                    } else if f.cfg.max_downloads_per_day.is_some() {
                        Some(24u32)
                    } else if f.effective_hourly_limit().is_some() {
                        Some(1u32)
                    } else {
                        None
                    }
                })
                .max();
            (dedup_h, rate_h)
        };
        let Some(query_hours) = max_dedup_hours.into_iter().chain(max_rate_hours).max() else {
            *restored_flag = true;
            return Ok(0);
        };

        let cache_limit = self
            .dup_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .capacity();
        let now = Utc::now();
        let since = filters::dedup_cutoff(now, query_hours);
        let dedup_since = max_dedup_hours.map(|h| filters::dedup_cutoff(now, h));
        let rate_since = max_rate_hours.map(|h| filters::dedup_cutoff(now, h));
        let rows = store
            .list_matched_announces_since(since, cache_limit)
            .await?;

        let mut restored_count = 0usize;
        {
            let mut cache = self.dup_cache.lock().unwrap_or_else(|e| e.into_inner());
            let mut rl = self.rate_limiter.lock().unwrap_or_else(|e| e.into_inner());
            // Store returns newest-first; insert oldest-first so bounded LRU eviction
            // retains the most recent accepted announces.
            for row in rows.iter().rev() {
                if !is_accepted_matched_announce(row) || row.created_at < since {
                    continue;
                }
                if dedup_since.is_some_and(|ds| row.created_at >= ds) {
                    let keys = filters::AnnounceKeys::new(
                        &row.tracker_key,
                        &row.title,
                        row.info_hash.as_deref(),
                    );
                    cache.record_at(keys, row.created_at);
                    restored_count += 1;
                }
                if rate_since.is_some_and(|rs| row.created_at >= rs) {
                    if let Some(ref fid) = row.matched_filter_id {
                        rl.record_at(fid, row.created_at);
                    }
                }
            }
        }
        *restored_flag = true;
        Ok(restored_count)
    }

    pub fn current_filters(&self) -> Vec<RacerFilterConfig> {
        self.filters
            .read()
            .map(|g| g.clone())
            .unwrap_or_else(|e| e.into_inner().clone())
    }

    pub fn test_filters(&self, announce: &IrcAnnounce) -> FilterTestResult {
        if let Some(reason) = self.filter_error() {
            return FilterTestResult {
                matched: None,
                rejections: vec![FilterRejection {
                    filter_id: String::new(),
                    filter_name: "filters".into(),
                    reason,
                }],
            };
        }
        let guard = self
            .compiled_filters
            .read()
            .unwrap_or_else(|e| e.into_inner());
        evaluate_compiled_filters(announce, &guard)
    }

    /// Share dispatch, policy and connection state with callbacks owned by
    /// this engine. They must not retain their own supervisor or task list.
    pub fn callback_handle(&self) -> Self {
        Self {
            supervisor: Default::default(),
            extra_tasks: Default::default(),
            ..self.clone()
        }
    }

    pub fn build_supervisor(&self, cancel: CancellationToken) -> RacerNetworkSupervisor {
        RacerNetworkSupervisor::new(Arc::new(self.callback_handle()), cancel)
    }

    /// Immediately trips the emergency IRC kill-switch and notifies all active IRC connections to disconnect.
    pub fn trigger_emergency_disconnect(&self, network: &str, reason: impl Into<String>) {
        let reason_str = reason.into();
        error!(
            network = %network,
            reason = %reason_str,
            "EMERGENCY IRC KILL-SWITCH TRIGGERED: disconnecting immediately"
        );
        self.kill_switched.store(true, Ordering::SeqCst);
        {
            let mut ks = self
                .kill_switch_reason
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if ks.is_none() {
                *ks = Some(reason_str.clone());
            }
        }
        {
            let mut txs = self.outbound_txs.lock().unwrap_or_else(|e| e.into_inner());
            txs.clear();
        }
        {
            let mut tel = self.telemetry.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(t) = Self::find_telemetry_mut(&mut tel, network) {
                t.connected = false;
                t.joined_channels.clear();
                t.last_error = Some(reason_str.clone());
            }
        }
        self.record_channel_line(
            network,
            "#kill-switch",
            ChannelTranscriptLine {
                at: Utc::now(),
                kind: "kill_switch".to_string(),
                sender: "GUARD".to_string(),
                text: reason_str,
                is_self: false,
                authorized_email_uid: None,
            },
        );
        self.disconnect_notify.notify_waiters();
    }

    fn record_channel_line(&self, network: &str, channel: &str, line: ChannelTranscriptLine) {
        let key = format!(
            "{}:{}",
            network.to_ascii_lowercase(),
            channel.to_ascii_lowercase()
        );
        let mut guard = self
            .channel_transcripts
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let buf = guard
            .entry(key)
            .or_insert_with(|| VecDeque::with_capacity(irc::MAX_CHANNEL_HISTORY_LINES));
        while buf.len() >= irc::MAX_CHANNEL_HISTORY_LINES {
            buf.pop_front();
        }
        buf.push_back(line);
    }

    fn record_authorized_send(&self, network: &str, out: &AuthorizedIrcOutbound) {
        let now = Utc::now();
        let cutoff = now - ChronoDuration::seconds(60);
        {
            let mut guard = self
                .recent_authorized_sends
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            while guard.front().is_some_and(|(at, _, _, _)| *at < cutoff) {
                guard.pop_front();
            }
            guard.push_back((
                now,
                network.to_ascii_lowercase(),
                out.target.to_ascii_lowercase(),
                out.line.trim().to_string(),
            ));
        }
        self.outbound_messages_sent.fetch_add(1, Ordering::Relaxed);
        {
            let mut audit = self
                .outbound_audit
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            while audit.len() >= OUTBOUND_AUDIT_CAP {
                audit.pop_front();
            }
            audit.push_back(OutboundAuditEntry {
                at: now,
                network: network.to_string(),
                target: out.target.clone(),
                email_uid: out.proof.email_uid,
                thread_id: out.proof.thread_id.clone(),
                sender_email: out.proof.sender_email.clone(),
                preview: out.line.chars().take(120).collect(),
            });
        }
    }

    fn was_recently_authorized(&self, network: &str, target: &str, text: &str) -> bool {
        let cutoff = Utc::now() - ChronoDuration::seconds(60);
        let net_low = network.to_ascii_lowercase();
        let target_low = target.to_ascii_lowercase();
        let trimmed = text.trim();
        let guard = self
            .recent_authorized_sends
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.iter().any(|(at, n, t, line)| {
            *at >= cutoff && *n == net_low && *t == target_low && line == trimmed
        })
    }

    pub fn publish_irc_mention(
        &self,
        network: &str,
        channel: &str,
        sender: &str,
        is_direct_message: bool,
        message: String,
        context_lines: Vec<String>,
    ) -> bool {
        let now = Utc::now();
        let cutoff = now - ChronoDuration::minutes(10);
        {
            let mut guard = self
                .mention_history
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let q = guard.entry(network.to_string()).or_default();
            while q.front().is_some_and(|t| *t < cutoff) {
                q.pop_front();
            }
            if q.len() >= 10 {
                warn!(network = %network, "IRC mention/DM alert rate limit reached (10/10m); suppressing notification");
                return false;
            }
            q.push_back(now);
        }

        let truncated_msg: String = message.chars().take(500).collect();
        let tail_ctx: Vec<String> = context_lines
            .into_iter()
            .rev()
            .take(50)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();

        info!(
            network = %network,
            channel = %channel,
            sender = %sender,
            is_dm = is_direct_message,
            context_count = tail_ctx.len(),
            "IRC mention/DM detected; publishing notification event"
        );
        self.events.publish(MonarrEvent::IrcMentioned {
            network: network.to_string(),
            channel: channel.to_string(),
            sender: sender.to_string(),
            is_direct_message,
            message: truncated_msg,
            context_lines: tail_ctx,
            at: now,
        });
        true
    }

    pub fn send_irc_reply(
        &self,
        network: &str,
        target: &str,
        lines: Vec<String>,
        blocked_channels: &[String],
        proof: EmailBridgeReplyProof,
    ) -> std::result::Result<usize, String> {
        if self.is_kill_switched() || self.is_network_kill_switched(network) {
            return Err(
                "IRC emergency kill-switch is active for this network; outbound replies disabled"
                    .to_string(),
            );
        }
        if proof.email_uid == 0
            || proof.thread_id.trim().is_empty()
            || proof.sender_email.trim().is_empty()
        {
            self.trigger_network_disconnect(
                network,
                "attempted outbound IRC reply without verified email-bridge proof",
            );
            return Err(
                "outbound IRC reply rejected: missing verified email-bridge proof (network disconnected)"
                    .to_string(),
            );
        }
        let clean_target = target.trim();
        if is_invalid_irc_target(clean_target) {
            return Err("invalid IRC reply target".to_string());
        }
        if is_blocked_btn_reply_target(clean_target)
            || is_forbidden_irc_invite(clean_target, "")
            || blocked_channels
                .iter()
                .any(|b| b.trim().eq_ignore_ascii_case(clean_target))
        {
            return Err(format!(
                "outbound IRC replies to '{clean_target}' are blocked by policy"
            ));
        }

        let mut sanitized = Vec::new();
        for raw in lines {
            let cleaned: String = raw
                .chars()
                .filter(|c| !c.is_control())
                .collect::<String>()
                .trim()
                .to_string();
            if cleaned.is_empty() {
                continue;
            }
            if cleaned.starts_with('/') {
                return Err("slash IRC commands are rejected for safety".to_string());
            }
            let capped: String = cleaned.chars().take(380).collect();
            if is_forbidden_irc_invite(clean_target, &capped) {
                return Err(
                    "outbound IRC replies to CableGuy or containing IRCKey are blocked by policy"
                        .to_string(),
                );
            }
            sanitized.push(capped);
        }
        if sanitized.is_empty() {
            return Err("reply contained no non-empty text lines".to_string());
        }

        let tx = {
            let guard = self.outbound_txs.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(network))
                .map(|(_, tx)| tx.clone())
        }
        .ok_or_else(|| format!("IRC network '{network}' is not currently connected"))?;

        let mut queued = 0usize;
        for line in sanitized {
            tx.try_send(AuthorizedIrcOutbound {
                target: clean_target.to_string(),
                line,
                proof: proof.clone(),
            })
            .map_err(|err| match err {
                mpsc::error::TrySendError::Full(_) => {
                    format!("IRC outbound queue full for '{network}' (64 pending messages)")
                }
                mpsc::error::TrySendError::Closed(_) => {
                    format!("IRC outbound queue closed for '{network}'")
                }
            })?;
            queued += 1;
        }
        Ok(queued)
    }

    pub fn status_snapshot(&self) -> Value {
        let networks: Vec<NetworkTelemetry> = {
            let inv = self
                .invite_history
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let cutoff = Utc::now() - ChronoDuration::hours(1);
            let tel = self.telemetry.lock().unwrap_or_else(|e| e.into_inner());
            let mut list: Vec<NetworkTelemetry> = tel
                .iter()
                .map(|(name, t)| {
                    let mut copy = t.clone();
                    copy.invites_sent_last_hour = inv
                        .get(name)
                        .map(|q| q.iter().filter(|ts| **ts >= cutoff).count())
                        .unwrap_or(0);
                    copy
                })
                .collect();
            list.sort_by(|a, b| a.server.cmp(&b.server));
            list
        };
        let recent: Vec<ObservedAnnounce> = {
            let rec = self
                .recent_announces
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            rec.iter()
                .rev()
                .cloned()
                .map(|mut ann| {
                    ann.download_url = redact_url_secrets(&ann.download_url);
                    ann
                })
                .collect()
        };
        let kill_switch_reason = self
            .kill_switch_reason
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let outbound_audit: Vec<OutboundAuditEntry> = {
            let audit = self
                .outbound_audit
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            audit.iter().rev().cloned().collect()
        };
        let channel_transcripts: BTreeMap<String, Vec<ChannelTranscriptLine>> = {
            let guard = self
                .channel_transcripts
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            guard
                .iter()
                .map(|(k, v)| (k.clone(), v.iter().cloned().collect()))
                .collect()
        };
        let network_kill_switches: BTreeMap<String, String> = {
            let guard = self
                .network_kill_switches
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            guard.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
        };
        let filter_count = self.compiled_filters.read().map(|g| g.len()).unwrap_or(0);
        json!({
            "listen_only": self.is_listen_only(),
            "kill_switched": self.is_kill_switched(),
            "kill_switch_reason": kill_switch_reason,
            "network_kill_switches": network_kill_switches,
            "outbound_messages_sent": self.outbound_messages_sent.load(Ordering::Relaxed),
            "outbound_audit": outbound_audit,
            "networks": networks,
            "recent_announces": recent,
            "channel_transcripts": channel_transcripts,
            "filter_count": filter_count,
            "filter_error": self.filter_error(),
            "definitions_count": shared_definitions().len(),
            "staged_secrets_count": self.secret_cache.len(),
        })
    }

    fn allow_invite(&self, network_name: &str, max_per_hour: u32) -> bool {
        if max_per_hour == 0 {
            return false;
        }
        let now = Utc::now();
        let cutoff = now - ChronoDuration::hours(1);
        let mut guard = self
            .invite_history
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let q = guard.entry(network_name.to_string()).or_default();
        while q.front().is_some_and(|t| *t < cutoff) {
            q.pop_front();
        }
        if q.len() >= max_per_hour as usize {
            return false;
        }
        q.push_back(now);
        true
    }

    fn record_observation(&self, network_name: &str, ann: &IrcAnnounce) {
        let now = Utc::now();
        {
            let mut tel = self.telemetry.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(t) = Self::find_telemetry_mut(&mut tel, network_name) {
                t.announces_seen += 1;
                t.last_announce_at = Some(now);
            }
        }
        {
            let mut rec = self
                .recent_announces
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            while rec.len() >= RECENT_ANNOUNCE_CAP {
                rec.pop_front();
            }
            let safe_download_url = if IrcAnnounceLocator::is_irc_locator(&ann.download_url) {
                ann.download_url.clone()
            } else {
                redact_url_secrets(&ann.download_url)
            };
            rec.push_back(ObservedAnnounce {
                tracker: ann.tracker.clone(),
                title: redact_racer_preview_text(&ann.title),
                download_url: safe_download_url,
                size_bytes: ann.size_bytes,
                is_freeleech: ann.is_freeleech,
                at: now,
            });
        }
    }

    fn sanitize_and_stage_locator(
        &self,
        announce_id: &str,
        tracker_key: &str,
        announce: &mut IrcAnnounce,
        raw_secret_url: Option<SecretString>,
    ) {
        if let Some(secret_url) = raw_secret_url {
            let staged_uri =
                self.secret_cache
                    .stage_url(announce_id, tracker_key, secret_url, true);
            if !IrcAnnounceLocator::is_irc_locator(&announce.download_url)
                || announce.download_url.ends_with("/pending")
            {
                announce.download_url = staged_uri;
            }
            return;
        }
        if !IrcAnnounceLocator::is_irc_locator(&announce.download_url)
            && (url_contains_sensitive_params(&announce.download_url)
                || redact_url_secrets(&announce.download_url) != announce.download_url)
        {
            let secret = SecretString::new(announce.download_url.clone());
            announce.download_url =
                self.secret_cache
                    .stage_url(announce_id, tracker_key, secret, true);
        }
    }

    fn can_dispatch_live(&self) -> bool {
        !self.is_kill_switched() && !self.is_listen_only()
    }

    fn suppressed_dispatch_reason(&self) -> String {
        if self.is_kill_switched() {
            return "dispatch suppressed by kill-switch".to_string();
        }
        if self.is_listen_only() {
            return "dispatch suppressed by listen-only mode".to_string();
        }
        "dispatch suppressed".to_string()
    }

    fn rollback_admission_budget(
        &self,
        recorded_rate_filter: Option<(String, DateTime<Utc>)>,
        recorded_dedup_keys: Option<(crate::filters::AnnounceKeys, DateTime<Utc>)>,
    ) {
        if let Some((filter_id, at)) = recorded_rate_filter {
            let mut rl = self.rate_limiter.lock().unwrap_or_else(|e| e.into_inner());
            rl.remove_at(&filter_id, at);
        }
        if let Some((keys, at)) = recorded_dedup_keys {
            let mut cache = self.dup_cache.lock().unwrap_or_else(|e| e.into_inner());
            cache.remove_if_at(&keys, at);
        }
    }

    fn persist_and_publish_implicit_catalog(
        &self,
        row: RacerAnnounceRow,
        delay: Duration,
        recorded_rate_filter: Option<(String, DateTime<Utc>)>,
        recorded_dedup_keys: Option<(crate::filters::AnnounceKeys, DateTime<Utc>)>,
        build_event: impl FnOnce() -> MonarrEvent + Send + 'static,
    ) {
        if let Some(store) = self.store.read().unwrap_or_else(|e| e.into_inner()).clone() {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let eng = self.clone();
                handle.spawn(async move {
                    if let Err(e) = store
                        .insert_announce_and_prune(&row, MAX_RACER_ANNOUNCES_ROWS)
                        .await
                    {
                        eng.rollback_admission_budget(recorded_rate_filter, recorded_dedup_keys);
                        warn!(
                            announce_id = %row.id,
                            error = %e,
                            "failed persisting racer_announces row; dropping implicit release announce"
                        );
                        return;
                    }
                    if !delay.is_zero() {
                        tokio::time::sleep(delay).await;
                    }
                    let blocked_reason = if !eng.can_dispatch_live() {
                        Some(eng.suppressed_dispatch_reason())
                    } else {
                        let (canonical_key, locator_key, norm_ih) =
                            monarr_db::Database::canonical_release_identity(
                                row.info_hash.as_deref(),
                                None,
                                Some(row.tracker_key.as_str()),
                                Some(row.download_locator.as_str()),
                                Some(row.title.as_str()),
                            );
                        match store
                            .is_release_blocklisted(
                                norm_ih.as_deref(),
                                Some(&canonical_key),
                                locator_key.as_deref(),
                                &row.title,
                            )
                            .await
                        {
                            Ok(true) => Some("release blocklisted".to_string()),
                            Err(e) => Some(format!("blocklist check failed: {e}")),
                            Ok(false) => None,
                        }
                    };
                    if let Some(reason) = blocked_reason {
                        eng.rollback_admission_budget(recorded_rate_filter, recorded_dedup_keys);
                        let rejected_summary = vec![ActionExecutionSummary {
                            action_id: "implicit_internal_catalog".to_string(),
                            action_type: "internal_catalog".to_string(),
                            status: "rejected".to_string(),
                            latency_ms: 0,
                            detail: Some(reason),
                        }];
                        if let Err(e) = store
                            .update_announce_actions(&row.id, &rejected_summary)
                            .await
                        {
                            warn!(
                                announce_id = %row.id,
                                error = %e,
                                "failed updating implicit InternalCatalog rejected summary after dispatch suppression"
                            );
                        }
                    } else {
                        eng.events.publish(build_event());
                    }
                });
            } else {
                self.rollback_admission_budget(recorded_rate_filter, recorded_dedup_keys);
                warn!(
                    announce_id = %row.id,
                    "no tokio runtime available to persist racer_announces row; dropping implicit release announce"
                );
            }
        } else if !delay.is_zero() {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let eng = self.clone();
                handle.spawn(async move {
                    tokio::time::sleep(delay).await;
                    if eng.can_dispatch_live() {
                        eng.events.publish(build_event());
                    } else {
                        eng.rollback_admission_budget(recorded_rate_filter, recorded_dedup_keys);
                    }
                });
            }
        } else if self.can_dispatch_live() {
            self.events.publish(build_event());
        } else {
            self.rollback_admission_budget(recorded_rate_filter, recorded_dedup_keys);
        }
    }

    fn persist_announce_async(&self, row: RacerAnnounceRow) {
        let Some(store) = self.store.read().unwrap_or_else(|e| e.into_inner()).clone() else {
            return;
        };
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                if let Err(e) = store
                    .insert_announce_and_prune(&row, MAX_RACER_ANNOUNCES_ROWS)
                    .await
                {
                    warn!(error = %e, "failed persisting racer_announces row");
                }
            });
        }
    }

    fn build_announce_row(
        announce_id: &str,
        origin: (&str, &str, &str),
        announce: &IrcAnnounce,
        matched: Option<(&str, &str)>,
        decision: &str,
        rejection_reason: Option<String>,
    ) -> RacerAnnounceRow {
        let (channel, sender, tracker_key) = origin;
        let safe_locator = if IrcAnnounceLocator::is_irc_locator(&announce.download_url) {
            announce.download_url.clone()
        } else {
            redact_url_secrets(&announce.download_url)
        };
        RacerAnnounceRow {
            id: announce_id.to_string(),
            network_id: Some(announce.tracker.clone()),
            tracker_key: tracker_key.to_string(),
            channel: channel.to_string(),
            sender: sender.to_string(),
            title: announce.title.clone(),
            category: announce.metadata.as_ref().and_then(|m| m.category.clone()),
            size_bytes: announce.size_bytes,
            is_freeleech: announce.is_freeleech,
            is_fasttorrent: announce.metadata.as_ref().is_some_and(|m| m.fasttorrent),
            uploader: announce.metadata.as_ref().and_then(|m| m.uploader.clone()),
            info_hash: announce.metadata.as_ref().and_then(|m| m.info_hash.clone()),
            download_locator: safe_locator,
            matched_filter_id: matched.map(|(id, _)| id.to_string()),
            matched_filter_name: matched.map(|(_, name)| name.to_string()),
            decision: decision.to_string(),
            rejection_reason,
            action_summary: Vec::new(),
            created_at: Utc::now(),
        }
    }

    pub fn process_parsed_announce(
        &self,
        channel: &str,
        sender: &str,
        mut parsed: ParsedAnnounce,
    ) -> Option<FilterMatch> {
        let announce_id = generate_announce_id();
        self.sanitize_and_stage_locator(
            &announce_id,
            &parsed.tracker_key,
            &mut parsed.announce,
            parsed.raw_secret_url.take(),
        );
        let announce = parsed.announce;
        let tracker_key = parsed.tracker_key;
        let origin = (channel, sender, tracker_key.as_str());

        self.record_observation(&announce.tracker, &announce);

        if self.is_listen_only() {
            self.persist_announce_async(Self::build_announce_row(
                &announce_id,
                origin,
                &announce,
                None,
                "listen_only",
                None,
            ));
            self.events.publish(MonarrEvent::ReleaseAnnounced {
                source: "racer:listen_only".to_string(),
                tracker: announce.tracker,
                title: announce.title,
                download_url: announce.download_url,
                size_bytes: announce.size_bytes,
                is_freeleech: announce.is_freeleech,
                announce_id: Some(announce_id),
                filter_id: None,
                target_catalog: None,
                category_override: None,
                at: Utc::now(),
            });
            return None;
        }

        if let Some(reason) = self.filter_error() {
            self.persist_announce_async(Self::build_announce_row(
                &announce_id,
                origin,
                &announce,
                None,
                "rejected",
                Some(format!("filters failed to load: {reason}")),
            ));
            return None;
        }

        let compiled_filters = self
            .compiled_filters
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();

        if compiled_filters.is_empty() {
            let row =
                Self::build_announce_row(&announce_id, origin, &announce, None, "matched", None);
            self.persist_and_publish_implicit_catalog(row, Duration::ZERO, None, None, move || {
                MonarrEvent::ReleaseAnnounced {
                    source: "racer:catalog".to_string(),
                    tracker: announce.tracker,
                    title: announce.title,
                    download_url: announce.download_url,
                    size_bytes: announce.size_bytes,
                    is_freeleech: announce.is_freeleech,
                    announce_id: Some(announce_id),
                    filter_id: None,
                    target_catalog: Some("auto".to_string()),
                    category_override: None,
                    at: Utc::now(),
                }
            });
            return Some(FilterMatch {
                filter_name: "catalog".to_string(),
                delay_secs: 0,
                category: None,
            });
        }

        let eval = evaluate_compiled_filters(&announce, &compiled_filters);
        let Some(matched) = eval.matched else {
            let reason_summary = eval
                .rejections
                .iter()
                .take(4)
                .map(|r| format!("{}: {}", r.filter_name, r.reason))
                .collect::<Vec<_>>()
                .join("; ");
            self.persist_announce_async(Self::build_announce_row(
                &announce_id,
                origin,
                &announce,
                None,
                "rejected",
                if reason_summary.is_empty() {
                    None
                } else {
                    Some(reason_summary)
                },
            ));
            return None;
        };

        let matched_filter_cfg = compiled_filters.iter().find(|f| f.id == matched.filter_id);

        let configured_actions: Vec<RacerActionRow> = self
            .actions_by_filter
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&matched.filter_id)
            .cloned()
            .unwrap_or_default();

        let has_explicit_actions = configured_actions.iter().any(|a| a.enabled);
        let pipeline = self
            .action_pipeline
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();

        if has_explicit_actions && pipeline.is_none() {
            warn!(
                announce_id = %announce_id,
                filter = %matched.filter_name,
                "explicit actions configured without attached ActionPipeline; failing closed"
            );
            self.persist_announce_async(Self::build_announce_row(
                &announce_id,
                origin,
                &announce,
                Some((&matched.filter_id, &matched.filter_name)),
                "pipeline_unavailable",
                Some("explicit actions configured without attached ActionPipeline".to_string()),
            ));
            return None;
        }

        // Hold the duplicate check through the nonblocking admission decision.
        // No code waits on the action worker while holding either lock.
        let mut dedup = matched.dedup_window_hours.map(|hours| {
            (
                self.dup_cache.lock().unwrap_or_else(|e| e.into_inner()),
                hours,
            )
        });
        let keys = if let Some((cache, hours)) = &dedup {
            let ih = announce
                .metadata
                .as_ref()
                .and_then(|m| m.info_hash.as_deref());
            let Some(keys) = cache.unseen(&tracker_key, &announce.title, ih, *hours) else {
                drop(dedup);
                self.persist_announce_async(Self::build_announce_row(
                    &announce_id,
                    origin,
                    &announce,
                    Some((&matched.filter_id, &matched.filter_name)),
                    "duplicate",
                    Some("duplicate release within dedup_window_hours".to_string()),
                ));
                return None;
            };
            Some(keys)
        } else {
            None
        };

        // Dropping the permit on rate-limit rejection releases the slot.
        let slot = match pipeline
            .as_ref()
            .filter(|_| has_explicit_actions)
            .map(ActionPipeline::try_reserve_owned)
            .transpose()
        {
            Ok(slot) => slot,
            Err(e) => {
                drop(dedup);
                warn!(error = %e, "racer action queue saturated; dropping job");
                self.persist_announce_async(Self::build_announce_row(
                    &announce_id,
                    origin,
                    &announce,
                    Some((&matched.filter_id, &matched.filter_name)),
                    "queue_saturated",
                    Some(e.to_string()),
                ));
                return None;
            }
        };
        if !self.can_dispatch_live() {
            let reason = self.suppressed_dispatch_reason();
            drop(dedup);
            drop(slot);
            self.persist_announce_async(Self::build_announce_row(
                &announce_id,
                origin,
                &announce,
                Some((&matched.filter_id, &matched.filter_name)),
                "rejected",
                Some(reason),
            ));
            return None;
        }
        let store_opt = self.store.read().unwrap_or_else(|e| e.into_inner()).clone();
        if store_opt.is_some() && tokio::runtime::Handle::try_current().is_err() {
            drop(dedup);
            drop(slot);
            warn!(
                announce_id = %announce_id,
                "no tokio runtime available to persist racer_announces row; dropping announce before committing rate/dedup"
            );
            return None;
        }
        let admission_at = Utc::now();
        let mut recorded_rate_filter: Option<(String, DateTime<Utc>)> = None;
        if let Some(f) = matched_filter_cfg {
            let hourly = f.effective_hourly_limit();
            let daily = f.cfg.max_downloads_per_day;
            let weekly = f.cfg.max_downloads_per_week;
            if hourly.is_some() || daily.is_some() || weekly.is_some() {
                let mut rl = self.rate_limiter.lock().unwrap_or_else(|e| e.into_inner());
                if let Err(limit_reason) =
                    rl.check_and_record_at(&matched.filter_id, hourly, daily, weekly, admission_at)
                {
                    drop(rl);
                    drop(dedup);
                    drop(slot);
                    debug!(
                        filter = %matched.filter_name,
                        reason = %limit_reason,
                        title = %announce.title,
                        "racer rate limit hit; suppressing announce"
                    );
                    self.persist_announce_async(Self::build_announce_row(
                        &announce_id,
                        origin,
                        &announce,
                        Some((&matched.filter_id, &matched.filter_name)),
                        "rate_limited",
                        Some(limit_reason.to_string()),
                    ));
                    return None;
                }
                recorded_rate_filter = Some((matched.filter_id.clone(), admission_at));
            }
        }

        let recorded_dedup_keys = if let (Some((cache, _)), Some(keys)) = (&mut dedup, keys) {
            cache.record_at(keys.clone(), admission_at);
            Some((keys, admission_at))
        } else {
            None
        };
        drop(dedup);

        if let Some(slot) = slot {
            let mut enabled_actions: Vec<&RacerActionRow> =
                configured_actions.iter().filter(|a| a.enabled).collect();
            enabled_actions
                .sort_by(|a, b| a.priority.cmp(&b.priority).then_with(|| a.id.cmp(&b.id)));
            let pending_summaries: Vec<ActionExecutionSummary> = enabled_actions
                .into_iter()
                .map(|a| ActionExecutionSummary {
                    action_id: a.id.clone(),
                    action_type: a.action_type.clone(),
                    status: "pending".to_string(),
                    latency_ms: 0,
                    detail: None,
                })
                .collect();

            let mut row = Self::build_announce_row(
                &announce_id,
                origin,
                &announce,
                Some((&matched.filter_id, &matched.filter_name)),
                "matched",
                None,
            );
            row.action_summary = pending_summaries;

            let job = ActionJob {
                announce_id: announce_id.clone(),
                tracker_key: tracker_key.clone(),
                filter_id: matched.filter_id.clone(),
                filter_name: matched.filter_name.clone(),
                announce: announce.clone(),
                actions: configured_actions,
                dry_run: false,
            };

            if let Some(store) = store_opt {
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    let eng = self.clone();
                    handle.spawn(async move {
                        match store
                            .insert_announce_and_prune(&row, MAX_RACER_ANNOUNCES_ROWS)
                            .await
                        {
                            Ok(()) => {
                                if eng.can_dispatch_live() {
                                    slot.send(job);
                                } else {
                                    drop(slot);
                                    eng.rollback_admission_budget(
                                        recorded_rate_filter,
                                        recorded_dedup_keys,
                                    );
                                    let reason = eng.suppressed_dispatch_reason();
                                    let rejected_summaries: Vec<ActionExecutionSummary> = row
                                        .action_summary
                                        .into_iter()
                                        .map(|mut s| {
                                            s.status = "rejected".to_string();
                                            s.detail = Some(reason.clone());
                                            s
                                        })
                                        .collect();
                                    if let Err(e) = store
                                        .update_announce_actions(
                                            &job.announce_id,
                                            &rejected_summaries,
                                        )
                                        .await
                                    {
                                        warn!(
                                            announce_id = %job.announce_id,
                                            error = %e,
                                            "failed updating explicit action rejected summaries after dispatch suppression"
                                        );
                                    }
                                    warn!(
                                        announce_id = %job.announce_id,
                                        "kill-switch or listen-only activated before explicit action dispatch; dropping job"
                                    );
                                }
                            }
                            Err(e) => {
                                eng.rollback_admission_budget(
                                    recorded_rate_filter,
                                    recorded_dedup_keys,
                                );
                                warn!(
                                    announce_id = %job.announce_id,
                                    error = %e,
                                    "failed persisting racer_announces row; dropping explicit action job"
                                );
                            }
                        }
                    });
                } else {
                    self.rollback_admission_budget(recorded_rate_filter, recorded_dedup_keys);
                    warn!(
                        announce_id = %job.announce_id,
                        "no tokio runtime available to persist racer_announces row; dropping explicit action job"
                    );
                }
            } else if self.can_dispatch_live() {
                slot.send(job);
            } else {
                self.rollback_admission_budget(recorded_rate_filter, recorded_dedup_keys);
            }
            return Some(matched.into());
        }

        // Legacy / default implicit InternalCatalog action path:
        let row = Self::build_announce_row(
            &announce_id,
            origin,
            &announce,
            Some((&matched.filter_id, &matched.filter_name)),
            "matched",
            None,
        );

        let source = format!("racer:{}", matched.filter_name);
        let filter_id = Some(matched.filter_id.clone());
        let category_override = matched.category.clone();
        let target_catalog = matched.target_catalog.clone();
        let legacy_match: FilterMatch = matched.into();
        let delay = Duration::from_secs(legacy_match.delay_secs);
        self.persist_and_publish_implicit_catalog(
            row,
            delay,
            recorded_rate_filter,
            recorded_dedup_keys,
            move || MonarrEvent::ReleaseAnnounced {
                source,
                tracker: announce.tracker,
                title: announce.title,
                download_url: announce.download_url,
                size_bytes: announce.size_bytes,
                is_freeleech: announce.is_freeleech,
                announce_id: Some(announce_id),
                filter_id,
                target_catalog,
                category_override,
                at: Utc::now(),
            },
        );
        Some(legacy_match)
    }

    pub fn process_announce(&self, announce: IrcAnnounce) -> Option<FilterMatch> {
        let tracker_key = normalize_tracker_key(&announce.tracker);
        self.process_parsed_announce(
            "#announce",
            "bot",
            ParsedAnnounce {
                announce,
                tracker_key,
                raw_secret_url: None,
            },
        )
    }
}

fn is_accepted_matched_announce(row: &RacerAnnounceRow) -> bool {
    row.decision == "matched"
        && (row.action_summary.is_empty()
            || row
                .action_summary
                .iter()
                .any(|s| matches!(s.status.as_str(), "succeeded" | "pending")))
}

impl IrcHost for RacerEngine {
    fn is_kill_switched(&self) -> bool {
        self.is_kill_switched()
    }

    fn is_network_kill_switched(&self, network: &str) -> bool {
        self.is_network_kill_switched(network)
    }

    fn network_kill_switch_reason(&self, network: &str) -> Option<String> {
        self.network_kill_switch_reason(network)
    }

    fn disconnect_notify(&self) -> &Arc<Notify> {
        &self.disconnect_notify
    }

    fn register_outbound_tx(&self, network: &str, tx: mpsc::Sender<AuthorizedIrcOutbound>) {
        let mut guard = self.outbound_txs.lock().unwrap_or_else(|e| e.into_inner());
        guard.insert(network.to_string(), tx);
    }

    fn unregister_outbound_tx(&self, network: &str) {
        let mut guard = self.outbound_txs.lock().unwrap_or_else(|e| e.into_inner());
        guard.remove(network);
    }

    fn was_recently_authorized(&self, network: &str, target: &str, text: &str) -> bool {
        self.was_recently_authorized(network, target, text)
    }

    fn record_authorized_send(&self, network: &str, out: &AuthorizedIrcOutbound) {
        self.record_authorized_send(network, out);
    }

    fn trigger_network_disconnect(&self, network: &str, reason: String) {
        self.trigger_network_disconnect(network, reason);
    }

    fn trigger_emergency_disconnect(&self, network: &str, reason: String) {
        self.trigger_emergency_disconnect(network, reason);
    }

    fn record_channel_line(&self, network: &str, channel: &str, line: ChannelTranscriptLine) {
        self.record_channel_line(network, channel, line);
    }

    fn allow_invite(&self, network: &str, max_per_hour: u32) -> bool {
        self.allow_invite(network, max_per_hour)
    }

    fn set_connected(&self, network: &str, connected: bool, error: Option<String>) {
        let mut tel = self.telemetry.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(t) = Self::find_telemetry_mut(&mut tel, network) {
            t.connected = connected;
            if connected {
                t.last_connected_at = Some(Utc::now());
            }
            t.last_error = error;
        }
    }

    fn set_channel_joined(&self, network: &str, channel: &str, joined: bool) {
        let mut tel = self.telemetry.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(t) = Self::find_telemetry_mut(&mut tel, network) {
            if joined {
                t.joined_channels.insert(channel.to_string());
            } else {
                t.joined_channels
                    .retain(|c| !c.eq_ignore_ascii_case(channel));
            }
        }
    }

    fn record_reconnect(&self, network: &str, error: Option<String>) {
        let mut tel = self.telemetry.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(t) = Self::find_telemetry_mut(&mut tel, network) {
            t.connected = false;
            t.joined_channels.clear();
            t.reconnect_count += 1;
            t.last_error = error;
        }
    }

    fn on_announce(&self, _network: &str, channel: &str, sender: &str, parsed: ParsedAnnounce) {
        let _ = self.process_parsed_announce(channel, sender, parsed);
    }

    fn publish_mention(
        &self,
        network: &str,
        channel: &str,
        sender: &str,
        is_dm: bool,
        message: String,
        context_lines: Vec<String>,
    ) {
        let _ = self.publish_irc_mention(network, channel, sender, is_dm, message, context_lines);
    }

    fn emit_connection_changed(
        &self,
        network_id: &str,
        network_name: &str,
        connected: bool,
        reason: Option<String>,
    ) {
        self.events.publish(MonarrEvent::IrcConnectionChanged {
            network_id: network_id.to_string(),
            network_name: network_name.to_string(),
            connected,
            reason,
            at: Utc::now(),
        });
    }

    fn clear_network_kill_switch(&self, network: &str) {
        self.clear_network_kill_switch_flag(network);
    }

    fn register_network(&self, spec: &SupervisedNetworkSpec) {
        self.register_network(spec);
    }

    fn unregister_network(&self, network_name: &str) {
        self.unregister_network(network_name);
    }
}

#[async_trait]
impl Module for RacerEngine {
    fn id(&self) -> ModuleId {
        ModuleId::Racer
    }

    fn display_name(&self) -> &'static str {
        "IRC & RSS Racer (Listen-Only / Metrics)"
    }

    fn description(&self) -> &'static str {
        "Real-time multi-network IRC announce listener, Autobrr filter engine, and action pipeline"
    }

    async fn run(&self, cancel: CancellationToken) -> Result<()> {
        debug!(
            listen_only = self.is_listen_only(),
            networks = self.cfg.irc_networks.len(),
            filters = self.current_filters().len(),
            "racer module active"
        );
        let run_cancel = cancel.child_token();

        // 1. Spawn supervised ActionPipeline if deps were configured.
        let mut pipeline_handle = None;
        let action_deps = self
            .action_deps
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let spawned_pipeline = if let Some(deps) = action_deps {
            let (pipe, handle) = ActionPipeline::spawn_supervised(deps, run_cancel.child_token());
            self.attach_action_pipeline(pipe);
            pipeline_handle = Some(handle);
            true
        } else {
            false
        };

        // 2. Activate dynamic supervisor & reconcile DB networks if attached,
        // and restore dedup history on fresh boot if not already restored.
        let startup_store = self.store.read().unwrap_or_else(|e| e.into_inner()).clone();
        if startup_store.is_some() {
            if let Err(err) = self.restore_dedup_history().await {
                warn!(error = %err, "failed to restore racer dedup history on startup");
            }
        }
        let supervisor = self
            .supervisor
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(ref sup) = supervisor {
            sup.activate(run_cancel.child_token());
            if let Some(store) = startup_store {
                match store.load_enabled_network_specs().await {
                    Ok(specs) => sup.reconcile(specs).await,
                    Err(err) => {
                        warn!(error = %err, "failed to load racer networks from store on startup");
                    }
                }
            }
        }

        // 3. Spawn static config IRC networks (backward compatibility).
        let static_cancel = run_cancel.child_token();
        let host: Arc<dyn IrcHost> = Arc::new(self.clone());
        let mut handles = Vec::with_capacity(self.cfg.irc_networks.len());
        for net in &self.cfg.irc_networks {
            let spec = SupervisedNetworkSpec::from_config(net.clone());
            handles.push(tokio::spawn(run_irc_network(
                spec,
                Arc::clone(&host),
                static_cancel.clone(),
            )));
        }

        // 4. Spawn attached extra background tasks (e.g. IMAP bridge poller).
        let extra_fns: Vec<RacerExtraTaskFn> = self
            .extra_tasks
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let mut extra_handles = Vec::with_capacity(extra_fns.len());
        for task_fn in extra_fns {
            let fut = task_fn(run_cancel.child_token());
            extra_handles.push(tokio::spawn(fut));
        }

        // 5. Wait until cancelled or emergency kill-switch triggers clean teardown.
        loop {
            if self.is_kill_switched() {
                break;
            }
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = self.disconnect_notify.notified() => {
                    if self.is_kill_switched() {
                        break;
                    }
                }
            }
        }

        // 6. Teardown all supervised resources cleanly before returning.
        static_cancel.cancel();
        run_cancel.cancel();
        if let Some(ref sup) = supervisor {
            sup.deactivate_and_stop_all().await;
        }
        if spawned_pipeline {
            self.detach_action_pipeline();
        }
        if let Some(mut ph) = pipeline_handle {
            if tokio::time::timeout(Duration::from_secs(3), &mut ph)
                .await
                .is_err()
            {
                ph.abort();
                let _ = ph.await;
            }
        }
        for mut eh in extra_handles {
            if tokio::time::timeout(Duration::from_secs(3), &mut eh)
                .await
                .is_err()
            {
                eh.abort();
                let _ = eh.await;
            }
        }
        for mut h in handles {
            if tokio::time::timeout(Duration::from_secs(3), &mut h)
                .await
                .is_err()
            {
                h.abort();
                let _ = h.await;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::irc::MAX_CHANNEL_HISTORY_KEYS;
    use monarr_core::config::IrcNetworkConfig;
    use monarr_core::irc_locator::AnnounceDownloadResolver;
    use monarr_core::{
        AddTransferRequest, DeletePolicy, SecretString, SecretVault, TransferAction,
        TransferBackend, TransferBackendKind, TransferInfo, TransferState, TransferTuningPatch,
        DEFAULT_MAX_TORRENT_BYTES,
    };
    use monarr_db::Database;
    use monarr_kernel::http::HttpClientPool;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    #[test]
    fn strips_mirc_colors_and_parses_btn_and_ptp_announces() {
        let btn_raw = "\x0307Abbott Elementary\x0f | \x0303S06E07\x0f | \x02One Hundred\x02 | 720p / WEB-DL / MKV / H.264 | \x0311Abbott.Elementary.S06E07.One.Hundred.720p.AMZN.WEB-DL.DDP5.1.H.264-NTb\x0f | 1.12 GiB | https://broadcasthe.net/torrents.php?id=991&torrentid=445566";
        let btn_net = IrcNetworkConfig {
            name: "btn".into(),
            tracker_preset: Some("btn".into()),
            ..Default::default()
        };
        let ann = parse_announce_for_network(&btn_net, btn_raw).unwrap();
        assert_eq!(ann.tracker, "btn");
        assert_eq!(
            ann.title,
            "Abbott.Elementary.S06E07.One.Hundred.720p.AMZN.WEB-DL.DDP5.1.H.264-NTb"
        );
        assert_eq!(ann.download_url, "irc://btn/torrent/445566");
        assert!(ann.size_bytes > 1_000_000_000);
        assert!(ann.is_freeleech);

        let ptp_raw = "\x0304Sinners [2025]\x0f - H.264 / MKV / WEB / 1080p - Freeleech - https://passthepopcorn.me/torrents.php?id=1122&torrentid=778899 - 8.40 GiB";
        let ptp_net = IrcNetworkConfig {
            name: "ptp".into(),
            tracker_preset: Some("ptp".into()),
            ..Default::default()
        };
        let ptp = parse_announce_for_network(&ptp_net, ptp_raw).unwrap();
        assert_eq!(ptp.tracker, "ptp");
        assert!(ptp.title.contains("Sinners [2025]"));
        assert_eq!(ptp.download_url, "irc://ptp/torrent/778899");
        assert!(ptp.is_freeleech);
    }

    #[test]
    fn parses_all_tracker_families_and_strips_secrets() {
        let defs = shared_definitions();
        assert!(defs.len() >= 14);

        let tl_net = IrcNetworkConfig {
            name: "torrentleech".into(),
            tracker_preset: Some("torrentleech".into()),
            ..Default::default()
        };
        let tl = parse_announce_for_network(
            &tl_net,
            "New Torrent Announcement: <Movies/HD> Name:'Dune.Part.Two.2024.2160p.WEB-DL.H265-GRP' uploaded by 'Anon' freeleech - https://www.torrentleech.org/torrent/5123456 - Size: 18.4 GiB",
        )
        .unwrap();
        assert_eq!(tl.download_url, "irc://torrentleech/torrent/5123456");
        assert!(tl.is_freeleech);
        assert_eq!(
            tl.metadata.as_ref().unwrap().category.as_deref(),
            Some("Movies/HD")
        );
        assert_eq!(
            tl.metadata.as_ref().unwrap().uploader.as_deref(),
            Some("Anon")
        );

        let ipt_net = IrcNetworkConfig {
            name: "ipt".into(),
            tracker_preset: Some("ipt".into()),
            ..Default::default()
        };
        let ipt = parse_announce_for_network(
            &ipt_net,
            "New [Movie/4K] Blade.Runner.2049.2017.2160p.UHD.BluRay-GRP - 42.1 GiB - https://iptorrents.com/t/887766 - Freeleech",
        )
        .unwrap();
        assert_eq!(ipt.download_url, "irc://ipt/torrent/887766");
        assert!(ipt.is_freeleech);

        let hdt_net = IrcNetworkConfig {
            name: "hdt".into(),
            tracker_preset: Some("hdt".into()),
            ..Default::default()
        };
        let hdt = parse_announce_for_network(
            &hdt_net,
            "[Movie/Blu-ray] Alien.1979.1080p.BluRay.x264-GRP [14.2 GiB] [Free] https://hd-torrents.org/details.php?id=998877",
        )
        .unwrap();
        assert_eq!(hdt.download_url, "irc://hdt/torrent/998877");
        assert!(hdt.is_freeleech);

        let red_net = IrcNetworkConfig {
            name: "red".into(),
            tracker_preset: Some("red".into()),
            ..Default::default()
        };
        let red = parse_announce_for_network(
            &red_net,
            "TORRENT: Artist - Album [2024] [Album] - FLAC / Lossless / WEB - https://redacted.sh/torrents.php?id=100&torrentid=202020 - 350 MiB",
        )
        .unwrap();
        assert_eq!(red.download_url, "irc://red/torrent/202020");

        let ops_net = IrcNetworkConfig {
            name: "ops".into(),
            tracker_preset: Some("ops".into()),
            ..Default::default()
        };
        let ops = parse_announce_for_network(
            &ops_net,
            "TORRENT: Composer - Symphony [2025] [Album] - FLAC / 24bit Lossless / WEB - https://orpheus.network/torrents.php?id=11&torrentid=303030 - 600 MiB",
        )
        .unwrap();
        assert_eq!(ops.download_url, "irc://ops/torrent/303030");

        let ab_net = IrcNetworkConfig {
            name: "animebytes".into(),
            tracker_preset: Some("animebytes".into()),
            ..Default::default()
        };
        let ab = parse_announce_for_network(
            &ab_net,
            "New Torrent: Frieren - Episode 01 [Anime] | 1.4 GiB | https://animebytes.tv/torrent/778899/download",
        )
        .unwrap();
        assert_eq!(ab.download_url, "irc://animebytes/torrent/778899");
    }

    #[test]
    fn a_release_name_is_not_a_freeleech_flag() {
        let is_freeleech = |preset: &str, line: &str| {
            let net = IrcNetworkConfig {
                name: preset.into(),
                tracker_preset: Some(preset.into()),
                ..Default::default()
            };
            parse_announce_for_network(&net, line).unwrap().is_freeleech
        };
        let tl = "New Torrent Announcement: <Movies/HD> Name:'Dune.2021.1080p.WEB-FLUX' uploaded by 'Anon' FLAG- https://www.torrentleech.org/torrent/5123456 - Size: 12.5 GB";
        assert!(!is_freeleech("torrentleech", &tl.replace("FLAG", "")));
        assert!(is_freeleech(
            "torrentleech",
            &tl.replace("FLAG", "freeleech ")
        ));
        assert!(!is_freeleech("red", "TORRENT: Artist - Album [2024] [Album] - FLAC / Lossless / WEB - https://redacted.sh/torrents.php?id=100&torrentid=202020 - 350 MiB"));
        assert!(!is_freeleech("hdt", "[Movie/Blu-ray] Free.Guy.2021.1080p.BluRay.x264-GRP [14.2 GiB] https://hd-torrents.org/details.php?id=998877"));
        assert!(!is_freeleech("bhd", "[Movies] - Promo.Night.2021.1080p-GRP - 14.2 GiB - https://beyond-hd.me/torrents/promo-night-2021.998877"));
    }

    #[test]
    fn a_filter_list_that_fails_to_load_matches_nothing() {
        let bad = RacerFilterConfig {
            title_regex: Some("(".into()),
            ..serde_json::from_value(serde_json::json!({ "name": "bad" })).unwrap()
        };
        let announce = IrcAnnounce {
            tracker: "hdt".into(),
            title: "Any.Release.1080p-GRP".into(),
            download_url: "irc://hdt/torrent/1".into(),
            size_bytes: 1024,
            is_freeleech: false,
            metadata: None,
        };
        let engine = RacerEngine::new(
            RacerConfig {
                listen_only: false,
                filters: vec![bad.clone()],
                ..Default::default()
            },
            EventBus::default(),
        );
        assert!(engine.process_announce(announce.clone()).is_none());
        assert!(engine.status_snapshot()["filter_error"].is_string());
        assert!(!engine.test_filters(&announce).rejections.is_empty());

        // An empty list is still catalog mode, a list of disabled filters is not.
        engine.set_filters(Vec::new());
        assert!(engine.filter_error().is_none());
        assert!(engine.process_announce(announce.clone()).is_some());
        engine.set_filters(vec![RacerFilterConfig {
            enabled: false,
            title_regex: None,
            ..bad.clone()
        }]);
        assert!(engine.process_announce(announce.clone()).is_none());

        engine.set_filters(vec![bad]);
        assert!(engine.process_announce(announce).is_none());
    }

    #[tokio::test]
    async fn stored_filters_are_imported_once_and_fail_closed_when_corrupt() {
        let db = Database::open_in_memory().unwrap();
        let store = Arc::new(RacerStore::new(Arc::new(db.clone())));
        let toml: Vec<RacerFilterConfig> = serde_json::from_value(serde_json::json!([
            { "name": "wanted", "title_regex": "Wanted" }
        ]))
        .unwrap();
        assert_eq!(store.migrate_toml_filters_if_empty(&toml).await.unwrap(), 1);
        assert_eq!(store.migrate_toml_filters_if_empty(&toml).await.unwrap(), 0);

        let engine = RacerEngine::new(
            RacerConfig {
                listen_only: false,
                ..Default::default()
            },
            EventBus::default(),
        );
        engine.attach_store(Arc::clone(&store));
        engine.reload_from_store().await.unwrap();
        let announce = |title: &str| IrcAnnounce {
            tracker: "hdt".into(),
            title: title.into(),
            download_url: format!("irc://hdt/torrent/{title}"),
            size_bytes: 1024,
            is_freeleech: false,
            metadata: None,
        };
        assert!(engine.process_announce(announce("Other.One-GRP")).is_none());
        assert!(engine
            .process_announce(announce("Wanted.One-GRP"))
            .is_some());

        for corrupt in ["not json", "[]"] {
            db.with_conn(move |conn| {
                conn.execute("UPDATE racer_filters SET filter_json = ?1", [corrupt])
                    .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
            .unwrap();
            assert!(engine.reload_from_store().await.is_err());
            assert!(engine.filter_error().is_some());
            assert!(engine
                .process_announce(announce("Wanted.Two-GRP"))
                .is_none());
        }
    }

    #[test]
    fn a_filter_request_with_an_unknown_field_is_refused() {
        let parse = |v| AutobrrFilterConfig::from_request(&v);
        let ok = parse(serde_json::json!({
            "id": "f1", "name": "Outer", "enabled": false,
            "filter": { "name": "Inner", "title_regex": "2160p" }
        }))
        .unwrap();
        assert_eq!((ok.name.as_str(), ok.enabled), ("Outer", false));
        assert_eq!(ok.title_regex.as_deref(), Some("2160p"));

        for bad in [
            serde_json::json!({ "name": "typo", "title_regexp": "2160p" }),
            serde_json::json!({ "name": "typo", "filter": { "title_regexp": "2160p" } }),
            serde_json::json!({ "name": "regex", "title_regex": "(" }),
            serde_json::json!({ "name": "shape", "filter": [] }),
            serde_json::json!({ "title_regex": "2160p" }),
        ] {
            assert!(parse(bad.clone()).is_err(), "{bad} must be refused");
        }
    }

    #[test]
    fn rate_limiter_enforces_max_grabs_per_hour_when_active() {
        let events = EventBus::default();
        let cfg = RacerConfig {
            listen_only: false,
            irc_networks: vec![],
            filters: vec![RacerFilterConfig {
                name: "capped-fl".into(),
                enabled: true,
                tracker: None,
                title_regex: Some(r"(?i)2160p".into()),
                exclude_regex: None,
                min_size_mb: None,
                max_size_mb: None,
                freeleech_only: false,
                delay_secs: 0,
                category: None,
                max_grabs_per_hour: Some(2),
                except_uploaders: Vec::new(),
                exclude_foreign: false,
                require_dual_audio: false,
                fasttorrent_only: false,
                categories: Vec::new(),
            }],
            ..Default::default()
        };
        let engine = RacerEngine::new(cfg, events);
        let ann = IrcAnnounce {
            tracker: "ptp".into(),
            title: "Movie.2024.2160p.REMUX".into(),
            download_url: "https://tracker.test/dl/1.torrent".into(),
            size_bytes: 1024 * 1024 * 1024,
            is_freeleech: true,
            metadata: None,
        };
        assert!(engine.process_announce(ann.clone()).is_some());
        assert!(engine.process_announce(ann.clone()).is_some());
        assert!(engine.process_announce(ann).is_none());
    }

    #[test]
    fn secret_redaction_stages_http_urls_so_eventbus_never_sees_passkeys() {
        let events = EventBus::default();
        let mut rx = events.subscribe();
        let engine = RacerEngine::new(
            RacerConfig {
                listen_only: false,
                ..Default::default()
            },
            events,
        );
        let ann = IrcAnnounce {
            tracker: "generic".into(),
            title: "Secret.Release.1080p-GRP".into(),
            download_url: "https://tracker.test/dl?id=42&passkey=ULTRA_SECRET_PK&authkey=AK999"
                .into(),
            size_bytes: 1024 * 1024,
            is_freeleech: true,
            metadata: None,
        };
        let _ = engine.process_announce(ann).unwrap();
        let ev = rx.try_recv().unwrap();
        let serialized = serde_json::to_string(&ev).unwrap();
        assert!(!serialized.contains("ULTRA_SECRET_PK"));
        assert!(!serialized.contains("AK999"));
        match ev {
            MonarrEvent::ReleaseAnnounced {
                download_url,
                announce_id,
                ..
            } => {
                let aid = announce_id.expect("announce_id expected");
                assert_eq!(download_url, format!("irc://staged/{aid}"));
                let cached = engine.secret_cache().resolve(&aid).unwrap();
                assert!(cached
                    .download_url
                    .expose_secret()
                    .contains("ULTRA_SECRET_PK"));
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[tokio::test]
    async fn announce_secret_cache_ttl_lru_eviction_and_resolver_work() {
        let cache = Arc::new(AnnounceSecretCache::with_capacity_and_ttl(
            2,
            Duration::from_millis(60),
        ));
        let u1 = cache.stage_url("a1", "generic", SecretString::new("https://t.test/1"), true);
        let u2 = cache.stage_url("a2", "generic", SecretString::new("https://t.test/2"), true);
        assert_eq!(u1, "irc://staged/a1");
        assert_eq!(u2, "irc://staged/a2");
        assert_eq!(cache.len(), 2);
        // Touch a1 so a2 is LRU and gets evicted on a3
        assert!(cache.resolve("a1").is_some());
        let _ = cache.stage_url("a3", "generic", SecretString::new("https://t.test/3"), true);
        assert!(cache.resolve("a2").is_none());
        assert!(cache.resolve("a3").is_some());

        // TTL expiry
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(cache.resolve("a3").is_none());

        // End-to-end resolver HTTP fetch + secret staging + bencode validation + BTN snatch block
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            for _ in 0..2 {
                if let Ok((mut sock, _)) = listener.accept().await {
                    let mut buf = [0u8; 1024];
                    let _ = sock.read(&mut buf).await;
                    let body = b"d8:announce19:http://tracker/ann4:infod4:name4:teste";
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/x-bittorrent\r\nContent-Disposition: attachment; filename=\"test.torrent\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.write_all(body).await;
                }
            }
        });

        let fresh_cache = Arc::new(AnnounceSecretCache::new());
        let staged_loc = fresh_cache.stage_url(
            "staged-ok",
            "generic",
            SecretString::new(format!(
                "http://127.0.0.1:{}/dl?passkey=SECRET_XYZ",
                addr.port()
            )),
            true,
        );
        let secrets = Arc::new(InMemorySecretProvider::new());
        secrets.set("ptp.authkey", "ak_val");
        secrets.set("ptp.passkey", "pk_val");
        let resolver = RacerAnnounceResolver::new(fresh_cache, HttpClientPool::new().unwrap())
            .with_secret_provider(secrets)
            .with_allow_private_urls(true);

        let ptp_spec = resolver
            .resolve_announced_download_url("irc://ptp/torrent/12345")
            .await
            .unwrap();
        assert_eq!(
            ptp_spec.download_url.expose_secret(),
            "https://passthepopcorn.me/torrents.php?action=download&id=12345&authkey=ak_val&torrent_pass=pk_val"
        );
        assert!(ptp_spec.no_proxy);

        let fetched = resolver
            .fetch_announced_torrent_bytes(&staged_loc, DEFAULT_MAX_TORRENT_BYTES)
            .await
            .unwrap();
        assert_eq!(fetched.filename.as_deref(), Some("test.torrent"));
        assert!(fetched.bytes.starts_with(b"d"));

        // Zero BTN HTML scraping enforcement
        let btn_html_err = resolver
            .resolve_announced_download_url("https://broadcasthe.net/torrents.php?id=777")
            .await
            .unwrap_err();
        assert!(matches!(btn_html_err, MonarrError::Policy(_)));
    }

    #[test]
    fn autobrr_complex_filter_matching_works_across_all_fields() {
        let mut cfg = AutobrrFilterConfig {
            id: Some("f-complex".into()),
            name: "4K-WEB-Internal".into(),
            enabled: true,
            priority: 1,
            trackers: vec!["btn".into(), "ptp".into()],
            match_releases: vec!["*WEB-DL*".into(), "/2160p/".into()],
            except_releases: vec!["*CAM*".into()],
            shows: vec!["Severance*".into()],
            seasons: Some("1-3".into()),
            episodes: Some("1-10".into()),
            years: Some("2022-2026".into()),
            resolutions: vec!["2160p".into()],
            sources: vec!["WEB-DL".into()],
            codecs: vec!["x265".into(), "HEVC".into()],
            containers: vec!["MKV".into()],
            origins: vec!["INTERNAL".into()],
            release_types: vec!["Episode".into()],
            freeleech_only: true,
            freeleech_percent: Some(100),
            min_size_mb: Some(500),
            max_size_mb: Some(10_000),
            uploaders: vec!["TrustedUp".into()],
            except_uploaders: vec!["BadUp".into()],
            tags: vec!["atmos".into()],
            except_tags: vec!["hc".into()],
            match_release_groups: vec!["NTb".into()],
            except_release_groups: vec!["YIFY".into()],
            ..Default::default()
        };
        let compiled = compile_filters(&[cfg.clone()]).unwrap();
        let good = IrcAnnounce {
            tracker: "btn".into(),
            title: "Severance.S02E05.2025.2160p.ATVP.WEB-DL.DDP5.1.Atmos.H.265-NTb".into(),
            download_url: "irc://btn/torrent/101".into(),
            size_bytes: 2 * 1024 * 1024 * 1024,
            is_freeleech: true,
            metadata: Some(AnnounceMetadata {
                category: Some("Episode".into()),
                series: Some("Severance".into()),
                uploader: Some("TrustedUp".into()),
                resolution: Some("2160p".into()),
                source: Some("WEB-DL".into()),
                codec: Some("HEVC".into()),
                container: Some("MKV".into()),
                year: Some(2025),
                season: Some(2),
                episode: Some(5),
                release_group: Some("NTb".into()),
                origin: Some("INTERNAL".into()),
                release_type: Some("Episode".into()),
                freeleech_percent: Some(100),
                tags: vec!["atmos".into(), "hdr".into()],
                ..Default::default()
            }),
        };
        assert!(evaluate_compiled_filters(&good, &compiled)
            .matched
            .is_some());

        // Rejects wrong origin
        let mut bad_origin = good.clone();
        bad_origin.metadata.as_mut().unwrap().origin = Some("SCENE".into());
        let res = evaluate_compiled_filters(&bad_origin, &compiled);
        assert!(res.matched.is_none());
        assert_eq!(res.rejections[0].reason, "origin_mismatch");

        // Rejects excluded release group
        let mut bad_grp = good.clone();
        bad_grp.metadata.as_mut().unwrap().release_group = Some("YIFY".into());
        let res_grp = evaluate_compiled_filters(&bad_grp, &compiled);
        assert!(res_grp.matched.is_none());

        // Rejects external_script safely
        cfg.external_script = Some("/bin/sh -c evil".into());
        assert!(matches!(
            compile_filters(&[cfg]),
            Err(MonarrError::Policy(_))
        ));

        // Hourly / Daily / Weekly rate limits
        let mut rl = FilterRateLimiter::new();
        assert!(rl
            .check_and_record("f1", Some(2), Some(5), Some(10))
            .is_ok());
        assert!(rl
            .check_and_record("f1", Some(2), Some(5), Some(10))
            .is_ok());
        assert_eq!(
            rl.check_and_record("f1", Some(2), Some(5), Some(10)),
            Err("rate_limit_hourly")
        );
    }

    #[tokio::test]
    async fn db_0023_crud_and_2000_row_ring_pruning_work() {
        let db = Arc::new(Database::open_in_memory().unwrap());
        let vault = Arc::new(SecretVault::ephemeral());
        let store = RacerStore::with_vault(Arc::clone(&db), Arc::clone(&vault));

        // Rejects CableGuy / IRCKey / #BTN-Support
        assert!(store
            .upsert_network(RacerNetworkUpsert {
                name: "btn-bad".into(),
                server: "irc.btn.test".into(),
                nick: "bot".into(),
                channels: vec!["#BTN-Support".into()],
                ..Default::default()
            })
            .await
            .is_err());
        assert!(store
            .upsert_network(RacerNetworkUpsert {
                name: "btn-bad2".into(),
                server: "irc.btn.test".into(),
                nick: "bot".into(),
                invite_bot: Some("CableGuy".into()),
                invite_command: Some(SecretString::new("ENTER")),
                ..Default::default()
            })
            .await
            .is_err());

        // Valid network seals password in Vault (never plaintext in DB)
        let net = store
            .upsert_network(RacerNetworkUpsert {
                id: Some("net-btn".into()),
                name: "btn".into(),
                definition_id: "btn".into(),
                server: "irc.broadcasthe.net".into(),
                port: 6697,
                use_tls: true,
                nick: "monarr_user".into(),
                auth_method: "nickserv".into(),
                channels: vec!["#BTN-Announce".into()],
                announce_bots: vec!["Barney".into()],
                password: Some(SecretString::new("SUPER_SECRET_NS_PW")),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(
            net.vault_secret_key.as_deref(),
            Some("irc.net-btn.nickserv_password")
        );
        let list = store.list_networks().await.unwrap();
        assert_eq!(list.len(), 1);
        let serialized_nets = serde_json::to_string(&list).unwrap();
        assert!(!serialized_nets.contains("SUPER_SECRET_NS_PW"));

        // Filter + action CRUD
        store
            .upsert_filter(&monarr_db::RacerFilterRow {
                id: "f-1".into(),
                name: "TV-4K".into(),
                enabled: true,
                priority: 1,
                filter_json: json!({ "name": "TV-4K", "enabled": true }),
                updated_at: Utc::now(),
            })
            .await
            .unwrap();
        let act = store
            .upsert_action(RacerActionUpsert {
                id: Some("act-1".into()),
                filter_id: "f-1".into(),
                name: "External Sonarr".into(),
                action_type: "external_arr".into(),
                enabled: true,
                priority: 0,
                continue_on_error: true,
                delay_secs: 0,
                max_grabs_per_hour: Some(10),
                retry_max: 2,
                retry_backoff_secs: 5,
                config_json: json!({ "app_kind": "sonarr", "base_url": "http://127.0.0.1:8989" }),
                api_key: Some(SecretString::new("SONARR_SECRET_KEY")),
            })
            .await
            .unwrap();
        assert_eq!(
            act.config_json["vault_api_key"].as_str(),
            Some("racer.action.act-1.api_key")
        );
        assert!(!serde_json::to_string(&act)
            .unwrap()
            .contains("SONARR_SECRET_KEY"));
        assert_eq!(store.list_actions(Some("f-1")).await.unwrap().len(), 1);

        // Rejects external_script action
        assert!(store
            .upsert_action(RacerActionUpsert {
                id: None,
                filter_id: "f-1".into(),
                name: "bad".into(),
                action_type: "external_script".into(),
                enabled: true,
                priority: 1,
                continue_on_error: true,
                delay_secs: 0,
                max_grabs_per_hour: None,
                retry_max: 0,
                retry_backoff_secs: 5,
                config_json: json!({}),
                api_key: None,
            })
            .await
            .is_err());

        // Bounded ring pruning (cap 2,000 rows; test with 10 -> 5 cap and check query/stats)
        for i in 0..10 {
            let row = RacerAnnounceRow {
                id: format!("ann-{i:03}"),
                network_id: Some("net-btn".into()),
                tracker_key: "btn".into(),
                channel: "#BTN-Announce".into(),
                sender: "Barney".into(),
                title: format!("Show.S01E{i:02}.1080p"),
                category: Some("Episode".into()),
                size_bytes: 1_000_000,
                is_freeleech: true,
                is_fasttorrent: false,
                uploader: Some("Up1".into()),
                info_hash: None,
                download_locator: format!("irc://btn/torrent/{i}"),
                matched_filter_id: Some("f-1".into()),
                matched_filter_name: Some("TV-4K".into()),
                decision: "matched".into(),
                rejection_reason: None,
                action_summary: Vec::new(),
                created_at: Utc::now() + ChronoDuration::seconds(i as i64),
            };
            store.insert_announce_and_prune(&row, 5).await.unwrap();
        }
        let queried = store
            .query_announces(&RacerAnnounceQuery::default())
            .await
            .unwrap();
        assert_eq!(queried.len(), 5);
        assert_eq!(queried[0].id, "ann-009");
        assert!(store
            .is_duplicate_announce("btn", "Show.S01E09.1080p", None, 24)
            .await
            .unwrap());
        let stats = store.announce_stats().await.unwrap();
        assert_eq!(stats.total_24h, 5);

        assert!(store.delete_network("net-btn").await.unwrap());
        assert!(store.delete_filter("f-1").await.unwrap());
        assert!(store.list_actions(None).await.unwrap().is_empty());
    }

    struct MockTransferClient {
        added: Arc<Mutex<Vec<AddTransferRequest>>>,
        tuned: Arc<Mutex<Vec<(String, TransferTuningPatch)>>>,
    }

    #[async_trait]
    impl TransferBackend for MockTransferClient {
        fn kind(&self) -> TransferBackendKind {
            TransferBackendKind::Qbittorrent
        }
        fn name(&self) -> &str {
            "mock-qbit"
        }
        async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
            Ok(Vec::new())
        }
        async fn get_transfer(&self, _info_hash: &str) -> Result<Option<TransferInfo>> {
            Ok(None)
        }
        async fn add_transfer(&self, req: AddTransferRequest) -> Result<TransferInfo> {
            let computed_hash = match &req.source {
                monarr_core::TransferSource::TorrentBytes(bytes) => {
                    monarr_metainfo::metainfo::TorrentMetainfo::from_bytes(bytes)
                        .map(|m| m.info_hash_v1_hex)
                        .unwrap_or_else(|_| "deadbeef01".into())
                }
                _ => "deadbeef01".into(),
            };
            let tags = req.tags.clone();
            self.added.lock().unwrap().push(req);
            Ok(TransferInfo {
                id: computed_hash.clone(),
                info_hash: computed_hash,
                name: "Test.Release".into(),
                backend: TransferBackendKind::Qbittorrent,
                instance_id: "mock-qbit".into(),
                state: TransferState::Downloading,
                is_private: true,
                tracker_domain: Some("broadcasthe.net".into()),
                category: Some("tv-race".into()),
                tags,
                save_path: "/downloads".into(),
                total_bytes: 1024,
                added_at: Utc::now(),
                ..TransferInfo::default()
            })
        }
        async fn control_transfer(
            &self,
            _info_hash: &str,
            _action: TransferAction,
            _delete_policy: DeletePolicy,
        ) -> Result<()> {
            Ok(())
        }
        async fn health_check(&self) -> Result<()> {
            Ok(())
        }
        async fn tune_transfer(&self, info_hash: &str, patch: &TransferTuningPatch) -> Result<()> {
            self.tuned
                .lock()
                .unwrap()
                .push((info_hash.to_string(), patch.clone()));
            Ok(())
        }
    }

    struct FixedFreeSpace(u64);
    #[async_trait::async_trait]
    impl RacerFreeSpaceProvider for FixedFreeSpace {
        async fn free_space_bytes(&self, _instance_id: Option<&str>) -> Option<u64> {
            Some(self.0)
        }
    }

    #[tokio::test]
    async fn transfer_client_action_single_shot_qbit_and_free_space_guard() {
        let cache = Arc::new(AnnounceSecretCache::new());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 512];
                let _ = sock.read(&mut buf).await;
                let mut body = b"d8:announce4:test4:infod6:lengthi1024e4:name1:x12:piece lengthi16384e6:pieces20:".to_vec();
                body.extend_from_slice(&[0x11u8; 20]);
                body.extend_from_slice(b"ee");
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.write_all(&body).await;
            }
        });
        let staged = cache.stage_url(
            "ann-tc-1",
            "btn",
            SecretString::new(format!("http://127.0.0.1:{}/t.torrent", addr.port())),
            true,
        );
        let resolver = Arc::new(
            RacerAnnounceResolver::new(cache, HttpClientPool::new().unwrap())
                .with_allow_private_urls(true),
        );
        let added = Arc::new(Mutex::new(Vec::new()));
        let tuned = Arc::new(Mutex::new(Vec::new()));
        let backend: Arc<dyn TransferBackend> = Arc::new(MockTransferClient {
            added: Arc::clone(&added),
            tuned: Arc::clone(&tuned),
        });
        let events = EventBus::default();
        let mut rx = events.subscribe();

        let ann = IrcAnnounce {
            tracker: "btn".into(),
            title: "Show.S01E01.1080p".into(),
            download_url: staged,
            size_bytes: 1024,
            is_freeleech: true,
            metadata: None,
        };

        let db = Arc::new(monarr_db::Database::open_in_memory().unwrap());
        let store = Arc::new(RacerStore::new(db));
        let gate: Arc<dyn RacerReservationGate> =
            Arc::new(StoreReservationGate::new(Arc::clone(&store)));

        // 1) Insufficient free_space_on_disk fails closed before hitting the transfer backend
        let low_space_exec = ActionExecutor::new(ActionExecutionDeps {
            resolver: Some(Arc::clone(&resolver) as Arc<dyn monarr_core::AnnounceDownloadResolver>),
            transfer_backend: Some(Arc::clone(&backend)),
            free_space_provider: Some(Arc::new(FixedFreeSpace(512))),
            store: Some(Arc::clone(&store)),
            reservation_gate: Some(Arc::clone(&gate)),
            events: events.clone(),
            ..Default::default()
        });
        let low_res = low_space_exec
            .execute_job(ActionJob {
                announce_id: "ann-tc-1".into(),
                tracker_key: "btn".into(),
                filter_id: "f1".into(),
                filter_name: "direct".into(),
                announce: ann.clone(),
                actions: vec![RacerActionRow {
                    id: "a-low-disk".into(),
                    filter_id: "f1".into(),
                    name: "low-disk".into(),
                    action_type: "transfer_client".into(),
                    enabled: true,
                    priority: 0,
                    continue_on_error: true,
                    delay_secs: 0,
                    max_grabs_per_hour: None,
                    retry_max: 0,
                    retry_backoff_secs: 5,
                    config_json: json!({ "category": "tv-race" }),
                    updated_at: Utc::now(),
                }],
                dry_run: false,
            })
            .await;
        assert_eq!(low_res[0].status, "rejected");
        assert!(added.lock().unwrap().is_empty());

        // 2) Sufficient free space pushes single-shot qBit add with limits (zero redundant tune_transfer RPC!)
        let exec = ActionExecutor::new(ActionExecutionDeps {
            resolver: Some(resolver),
            transfer_backend: Some(backend),
            free_space_provider: Some(Arc::new(FixedFreeSpace(10 * 1024 * 1024))),
            store: Some(store),
            reservation_gate: Some(gate),
            events: events.clone(),
            ..Default::default()
        });
        let ok_res = exec
            .execute_job(ActionJob {
                announce_id: "ann-tc-1".into(),
                tracker_key: "btn".into(),
                filter_id: "f1".into(),
                filter_name: "direct".into(),
                announce: ann,
                actions: vec![RacerActionRow {
                    id: "a-qbit".into(),
                    filter_id: "f1".into(),
                    name: "qbit-race".into(),
                    action_type: "transfer_client".into(),
                    enabled: true,
                    priority: 0,
                    continue_on_error: true,
                    delay_secs: 0,
                    max_grabs_per_hour: None,
                    retry_max: 0,
                    retry_backoff_secs: 5,
                    config_json: json!({
                        "category": "tv-race",
                        "tags": ["fast"],
                        "paused": false,
                        "max_ratio": 2.0,
                        "max_seeding_time_mins": 1440,
                        "upload_limit_kib": 5120
                    }),
                    updated_at: Utc::now(),
                }],
                dry_run: false,
            })
            .await;
        assert_eq!(ok_res[0].status, "succeeded");
        let pushed = added.lock().unwrap();
        assert_eq!(pushed.len(), 1);
        assert_eq!(pushed[0].ratio_limit, Some(2.0));
        assert_eq!(pushed[0].seeding_time_limit_mins, Some(1440));
        assert_eq!(pushed[0].up_limit_bps, Some(5120 * 1024));
        assert!(
            tuned.lock().unwrap().is_empty(),
            "qBit single-shot add must not invoke redundant tune_transfer RPC"
        );

        while let Ok(ev) = rx.try_recv() {
            assert!(!matches!(ev, MonarrEvent::ReleaseAnnounced { .. }));
        }
    }

    #[test]
    fn catalog_mode_publishes_racer_catalog_when_listen_only_false_and_no_filters() {
        let events = EventBus::default();
        let mut rx = events.subscribe();
        let cfg = RacerConfig {
            listen_only: false,
            irc_networks: vec![],
            filters: vec![],
            ..Default::default()
        };
        let engine = RacerEngine::new(cfg, events);
        let ann = IrcAnnounce {
            tracker: "btn".into(),
            title: "Show.S01E01.720p.WEB-DL-NTb".into(),
            download_url: "irc://btn/torrent/123456".into(),
            size_bytes: 512 * 1024 * 1024,
            is_freeleech: true,
            metadata: None,
        };
        let matched = engine
            .process_announce(ann)
            .expect("catalog match expected");
        assert_eq!(matched.filter_name, "catalog");
        assert_eq!(matched.delay_secs, 0);
        let ev = rx.try_recv().expect("ReleaseAnnounced event expected");
        match ev {
            MonarrEvent::ReleaseAnnounced {
                source,
                tracker,
                download_url,
                ..
            } => {
                assert_eq!(source, "racer:catalog");
                assert_eq!(tracker, "btn");
                assert_eq!(download_url, "irc://btn/torrent/123456");
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[tokio::test]
    async fn live_irc_listen_only_invite_flow_sends_zero_channel_spam() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen_client_lines = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_clone = Arc::clone(&seen_client_lines);

        tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let (r, mut w) = tokio::io::split(socket);
            let mut lines = BufReader::new(r).lines();

            w.write_all(b"PING :nonce123\r\n").await.unwrap();
            w.flush().await.unwrap();

            while let Ok(Some(line)) = lines.next_line().await {
                seen_clone
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(line.clone());
                if line.starts_with("PONG :nonce123") {
                    w.write_all(b":irc.test 001 monarrbot :Welcome\r\n")
                        .await
                        .unwrap();
                    w.flush().await.unwrap();
                } else if line.starts_with("PRIVMSG BroBot :ENTER #BTN-Announce") {
                    w.write_all(b":BroBot!bot@irc.test INVITE monarrbot :#BTN-Announce\r\n")
                        .await
                        .unwrap();
                    w.flush().await.unwrap();
                } else if line.starts_with("JOIN #BTN-Announce") {
                    w.write_all(b":monarrbot!u@host JOIN :#BTN-Announce\r\n")
                        .await
                        .unwrap();
                    w.write_all(
                        b":BroBot!bot@irc.test PRIVMSG #BTN-Announce :Abbott Elementary | \x0303S06E07\x0f | Abbott.Elementary.S06E07.720p.WEB-DL-NTb | 1.1 GiB | https://broadcasthe.net/torrents.php?id=10&torrentid=55555\r\n",
                    )
                    .await
                    .unwrap();
                    w.flush().await.unwrap();
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        });

        let events = EventBus::default();
        let mut rx = events.subscribe();
        let cfg = RacerConfig {
            listen_only: true,
            irc_networks: vec![IrcNetworkConfig {
                name: "btn".into(),
                tracker_preset: Some("btn".into()),
                server: "127.0.0.1".into(),
                port: addr.port(),
                use_tls: false,
                nick: "monarrbot".into(),
                invite_bot: Some("BroBot".into()),
                invite_command: Some(SecretString::new("ENTER #BTN-Announce monarrbot secretkey")),
                join_on_invite_only: true,
                channels: vec!["#BTN-Announce".into()],
                announce_bot: Some("BroBot".into()),
                reconnect_delay_secs: 1,
                max_reconnect_delay_secs: 4,
                max_invites_per_hour: 2,
                ..Default::default()
            }],
            filters: vec![],
            ..Default::default()
        };

        let engine = RacerEngine::new(cfg, events);
        let engine_status = engine.clone();
        let cancel = CancellationToken::new();
        let cancel_run = cancel.clone();
        let task = tokio::spawn(async move {
            let _ = engine.run(cancel_run).await;
        });

        let mut saw_release = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while !saw_release {
            let ev = tokio::time::timeout_at(deadline, rx.recv())
                .await
                .unwrap()
                .unwrap();
            if let MonarrEvent::ReleaseAnnounced {
                source,
                tracker,
                title,
                download_url,
                is_freeleech,
                ..
            } = ev
            {
                assert_eq!(source, "racer:listen_only");
                assert_eq!(tracker, "btn");
                assert_eq!(title, "Abbott.Elementary.S06E07.720p.WEB-DL-NTb");
                assert_eq!(download_url, "irc://btn/torrent/55555");
                assert!(is_freeleech);
                saw_release = true;
            }
        }

        let snap = engine_status.status_snapshot();
        assert_eq!(snap["listen_only"], true);
        assert_eq!(snap["networks"][0]["announces_seen"], 1);

        cancel.cancel();
        let _ = task.await;

        let sent = seen_client_lines.lock().unwrap().clone();
        assert!(sent.iter().any(|l| l.starts_with("PRIVMSG BroBot :ENTER")));
        assert!(!sent.iter().any(|l| l.starts_with("PRIVMSG #BTN-Announce")));
        assert!(!sent
            .iter()
            .any(|l| l.starts_with("WHO") || l.starts_with("LIST") || l.starts_with("NAMES")));
    }

    #[test]
    fn btn_multiline_assembler_parses_barney_four_line_format_and_ignores_chatter() {
        let net = IrcNetworkConfig {
            name: "btn".into(),
            tracker_preset: Some("btn".into()),
            ..Default::default()
        };
        let mut asm = BtnMultiLineAssembler::new();

        assert!(asm.feed(&net, "Random chatter in #BTN").is_empty());
        assert!(asm
            .feed(&net, "\x02NOW BROADCASTING!\x02 [ \x0311The Show S06E07 720p WEB-DL DD 5.1 H.264 - LP\x0f ]")
            .is_empty());
        assert!(asm
            .feed(&net, "[ Title: S06E07 ] [ Series: The Show ]")
            .is_empty());
        assert!(asm
            .feed(&net, "[ 2010 ] [ Episode ] [ MKV | x264 | WEB | P2P | TVDB: 42932 | 2.45 GB ] [ Uploader: Uploader1 ]")
            .is_empty());
        let out = asm.feed(
            &net,
            "[ https://broadcasthe.net/torrents.php?id=7338 / https://broadcasthe.net/torrents.php?action=download&id=9116 ]",
        );
        assert_eq!(out.len(), 1);
        assert_eq!(
            out[0].title,
            "The Show S06E07 720p WEB-DL DD 5.1 H.264 - LP"
        );
        assert_eq!(out[0].download_url, "irc://btn/torrent/9116");
        assert_eq!(out[0].size_bytes, 2_450_000_000);
        assert!(out[0].is_freeleech);

        assert!(asm
            .feed(&net, "NOW BROADCASTING! [ Other Show S01E02 1080p WEB-DL ]")
            .is_empty());
        assert!(asm
            .feed(&net, "[ Title: S01E02 ] [ Series: Other Show ]")
            .is_empty());
        assert!(asm
            .feed(
                &net,
                "[ 2026 ] [ Episode ] [ MKV | x265 | WEB | P2P ] [ Uploader: Anon ]"
            )
            .is_empty());
        let out2 = asm.feed(
            &net,
            "[ https://broadcasthe.net/torrents.php?id=100 / https://broadcasthe.net/torrents.php?action=download&id=202 ]",
        );
        assert_eq!(out2.len(), 1);
        assert_eq!(out2[0].download_url, "irc://btn/torrent/202");
        assert_eq!(out2[0].size_bytes, 0);
    }

    #[test]
    fn nick_mention_uses_word_boundaries() {
        assert!(message_mentions_nick("testusr: welcome!", "testusr"));
        assert!(message_mentions_nick(
            "hey @TESTUSR check this out",
            "testusr"
        ));
        assert!(message_mentions_nick("thanks testusr", "testusr"));
        assert!(!message_mentions_nick("nottestusrfoo is online", "testusr"));
        assert!(!message_mentions_nick(
            "testusr_alt is someone else",
            "testusr"
        ));
    }

    #[tokio::test]
    async fn btn_nickserv_autojoin_mention_buffer_and_user_reply_work_cleanly() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen_client_lines = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_clone = Arc::clone(&seen_client_lines);

        tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let (r, mut w) = tokio::io::split(socket);
            let mut lines = BufReader::new(r).lines();
            let mut script_started = false;

            while let Ok(Some(line)) = lines.next_line().await {
                seen_clone
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(line.clone());
                if line.starts_with("USER ") {
                    w.write_all(b":irc.test 001 testusr :Welcome\r\n")
                        .await
                        .unwrap();
                    w.flush().await.unwrap();
                } else if line.starts_with("PRIVMSG NickServ :IDENTIFY ns_secret") {
                    w.write_all(
                        b":NickServ!services@irc.test NOTICE testusr :Password accepted - you are now recognized.\r\n",
                    )
                    .await
                    .unwrap();
                    w.write_all(b":testusr!u@host JOIN :#BTN\r\n")
                        .await
                        .unwrap();
                    w.flush().await.unwrap();
                } else if line.starts_with("JOIN #BTN-Announce") && !script_started {
                    script_started = true;
                    w.write_all(b":testusr!u@host JOIN :#BTN-Announce\r\n")
                        .await
                        .unwrap();
                    w.write_all(
                        b":Barney!bot@irc.test PRIVMSG #BTN-Announce :NOW BROADCASTING! [ Abbott Elementary S06E07 1080p WEB-DL ]\r\n",
                    )
                    .await
                    .unwrap();
                    w.write_all(
                        b":Barney!bot@irc.test PRIVMSG #BTN-Announce :[ Title: S06E07 ] [ Series: Abbott Elementary ]\r\n",
                    )
                    .await
                    .unwrap();
                    w.write_all(
                        b":Barney!bot@irc.test PRIVMSG #BTN-Announce :[ 2026 ] [ Episode ] [ MKV | H.264 | WEB | TVDB: 402332 | 1.50 GB ] [ Uploader: Up1 ]\r\n",
                    )
                    .await
                    .unwrap();
                    w.write_all(
                        b":Barney!bot@irc.test PRIVMSG #BTN-Announce :[ https://broadcasthe.net/torrents.php?id=500 / https://broadcasthe.net/torrents.php?action=download&id=99001 ]\r\n",
                    )
                    .await
                    .unwrap();
                    w.write_all(b":alice!u@host PRIVMSG #BTN :anyone watching tonight?\r\n")
                        .await
                        .unwrap();
                    w.write_all(b":alice!u@host PRIVMSG #BTN :hey testusr check this\r\n")
                        .await
                        .unwrap();
                    w.write_all(b":bob!u@host PRIVMSG testusr :hi there\r\n")
                        .await
                        .unwrap();
                    w.write_all(
                        b":NickServ!s@irc.test PRIVMSG testusr :testusr ignored service msg\r\n",
                    )
                    .await
                    .unwrap();
                    w.flush().await.unwrap();
                } else if line == "QUIT" {
                    break;
                }
            }
        });

        let events = EventBus::default();
        let mut rx = events.subscribe();
        let cfg = RacerConfig {
            listen_only: true,
            irc_networks: vec![IrcNetworkConfig {
                name: "btn".into(),
                tracker_preset: Some("btn".into()),
                server: "127.0.0.1".into(),
                port: addr.port(),
                use_tls: false,
                nick: "testusr".into(),
                nickserv_password: Some(SecretString::new("ns_secret")),
                join_on_invite_only: false,
                channels: vec!["#BTN-Announce".into(), "#BTN".into()],
                announce_bot: Some("Barney".into()),
                reconnect_delay_secs: 1,
                max_reconnect_delay_secs: 4,
                ..Default::default()
            }],
            ..Default::default()
        };

        let engine = RacerEngine::new(cfg, events);
        let engine_ref = engine.clone();
        let cancel = CancellationToken::new();
        let cancel_run = cancel.clone();
        let task = tokio::spawn(async move {
            let _ = engine.run(cancel_run).await;
        });

        let mut saw_release = false;
        let mut saw_chan_mention = false;
        let mut saw_dm = false;

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !(saw_release && saw_chan_mention && saw_dm) {
            let ev = tokio::time::timeout_at(deadline, rx.recv())
                .await
                .unwrap()
                .unwrap();
            match ev {
                MonarrEvent::ReleaseAnnounced {
                    download_url,
                    title,
                    ..
                } => {
                    assert_eq!(title, "Abbott Elementary S06E07 1080p WEB-DL");
                    assert_eq!(download_url, "irc://btn/torrent/99001");
                    saw_release = true;
                }
                MonarrEvent::IrcMentioned {
                    is_direct_message: false,
                    channel,
                    sender,
                    message,
                    context_lines,
                    ..
                } => {
                    assert_eq!(channel, "#BTN");
                    assert_eq!(sender, "alice");
                    assert_eq!(message, "hey testusr check this");
                    assert!(context_lines
                        .iter()
                        .any(|l| l.contains("anyone watching tonight?")));
                    saw_chan_mention = true;
                }
                MonarrEvent::IrcMentioned {
                    is_direct_message: true,
                    sender,
                    message,
                    ..
                } => {
                    assert_eq!(sender, "bob");
                    assert_eq!(message, "hi there");
                    saw_dm = true;
                }
                _ => {}
            }
        }

        let valid_proof = EmailBridgeReplyProof {
            email_uid: 42,
            thread_id: "tid-abc123".into(),
            sender_email: "owner@example.com".into(),
        };

        let blocked = engine_ref.send_irc_reply(
            "btn",
            "#BTN-Announce",
            vec!["nope".into()],
            &["#BTN-Announce".into()],
            valid_proof.clone(),
        );
        assert!(blocked.is_err());
        assert!(!engine_ref.is_kill_switched());
        let sent_cnt = engine_ref
            .send_irc_reply(
                "btn",
                "#BTN",
                vec!["on it!".into()],
                &["#BTN-Announce".into()],
                valid_proof,
            )
            .unwrap();
        assert_eq!(sent_cnt, 1);

        tokio::time::sleep(Duration::from_millis(200)).await;
        let snap = engine_ref.status_snapshot();
        let joined: Vec<String> =
            serde_json::from_value(snap["networks"][0]["joined_channels"].clone()).unwrap();
        assert!(joined.contains(&"#BTN".to_string()));
        assert!(joined.contains(&"#BTN-Announce".to_string()));
        assert_eq!(snap["outbound_messages_sent"], 1);
        assert_eq!(snap["kill_switched"], false);

        cancel.cancel();
        let _ = task.await;

        let sent = seen_client_lines.lock().unwrap().clone();
        assert!(!sent.iter().any(|l| l.eq_ignore_ascii_case("JOIN #BTN")));
        assert_eq!(
            sent.iter()
                .filter(|l| l.starts_with("JOIN #BTN-Announce"))
                .count(),
            1
        );
        assert!(sent.iter().any(|l| l == "PRIVMSG #BTN :on it!"));
        assert!(!sent.iter().any(|l| l.starts_with("PRIVMSG #BTN-Announce")));
        assert!(!sent
            .iter()
            .any(|l| l.starts_with("WHO") || l.starts_with("LIST") || l.starts_with("NAMES")));
    }

    #[tokio::test]
    async fn unauthorized_self_speech_triggers_immediate_kill_switch_and_quit() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen_client_lines = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_clone = Arc::clone(&seen_client_lines);

        let srv = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let (r, mut w) = tokio::io::split(socket);
            let mut lines = BufReader::new(r).lines();

            while let Ok(Some(line)) = lines.next_line().await {
                seen_clone
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(line.clone());
                if line.starts_with("USER ") {
                    w.write_all(b":irc.test 001 testusr :Welcome\r\n")
                        .await
                        .unwrap();
                    w.write_all(b":testusr!u@host JOIN :#BTN\r\n")
                        .await
                        .unwrap();
                    w.write_all(b":testusr!u@host PRIVMSG #BTN :rogue message\r\n")
                        .await
                        .unwrap();
                    w.flush().await.unwrap();
                } else if line == "QUIT" {
                    break;
                }
            }
        });

        let events = EventBus::default();
        let cfg = RacerConfig {
            listen_only: true,
            irc_networks: vec![IrcNetworkConfig {
                name: "btn".into(),
                tracker_preset: Some("btn".into()),
                server: "127.0.0.1".into(),
                port: addr.port(),
                use_tls: false,
                nick: "testusr".into(),
                join_on_invite_only: false,
                channels: vec!["#BTN".into()],
                reconnect_delay_secs: 1,
                max_reconnect_delay_secs: 2,
                ..Default::default()
            }],
            ..Default::default()
        };

        let engine = RacerEngine::new(cfg, events);
        let engine_ref = engine.clone();
        let cancel = CancellationToken::new();
        let cancel_run = cancel.clone();
        let task = tokio::spawn(async move { engine.run(cancel_run).await });

        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("kill-switched network task must exit without reconnecting")
            .unwrap()
            .unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(2), srv).await;

        assert!(engine_ref.is_kill_switched());
        let snap = engine_ref.status_snapshot();
        assert_eq!(snap["kill_switched"], true);
        assert!(snap["kill_switch_reason"]
            .as_str()
            .unwrap()
            .contains("rogue message"));

        let refused = engine_ref.send_irc_reply(
            "btn",
            "#BTN",
            vec!["hi".into()],
            &[],
            EmailBridgeReplyProof {
                email_uid: 1,
                thread_id: "tid-1".into(),
                sender_email: "owner@example.com".into(),
            },
        );
        assert!(refused.is_err());

        let sent = seen_client_lines.lock().unwrap().clone();
        assert!(sent.iter().any(|l| l == "QUIT"));
    }

    #[tokio::test]
    async fn invalid_email_proof_rejected_and_scopes_disconnect_per_network() {
        let listener_btn = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr_btn = listener_btn.local_addr().unwrap();
        let seen_btn_lines = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_btn_clone = Arc::clone(&seen_btn_lines);

        let srv_btn = tokio::spawn(async move {
            let (socket, _) = listener_btn.accept().await.unwrap();
            let (r, mut w) = tokio::io::split(socket);
            let mut lines = BufReader::new(r).lines();

            while let Ok(Some(line)) = lines.next_line().await {
                seen_btn_clone
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(line.clone());
                if line.starts_with("USER ") {
                    w.write_all(b":irc.test 001 testusr :Welcome\r\n")
                        .await
                        .unwrap();
                    w.write_all(b":testusr!u@host JOIN :#BTN\r\n")
                        .await
                        .unwrap();
                    w.flush().await.unwrap();
                } else if line == "QUIT" {
                    break;
                }
            }
        });

        let listener_ptp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr_ptp = listener_ptp.local_addr().unwrap();
        let seen_ptp_lines = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_ptp_clone = Arc::clone(&seen_ptp_lines);

        let srv_ptp = tokio::spawn(async move {
            let (socket, _) = listener_ptp.accept().await.unwrap();
            let (r, mut w) = tokio::io::split(socket);
            let mut lines = BufReader::new(r).lines();

            while let Ok(Some(line)) = lines.next_line().await {
                seen_ptp_clone
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(line.clone());
                if line.starts_with("USER ") {
                    w.write_all(b":irc.ptp 001 testusr2 :Welcome\r\n")
                        .await
                        .unwrap();
                    w.write_all(b":testusr2!u@host JOIN :#PTP\r\n")
                        .await
                        .unwrap();
                    w.flush().await.unwrap();
                } else if line == "QUIT" {
                    break;
                }
            }
        });

        let engine = RacerEngine::new(
            RacerConfig {
                listen_only: true,
                irc_networks: vec![
                    IrcNetworkConfig {
                        name: "btn".into(),
                        tracker_preset: Some("btn".into()),
                        server: "127.0.0.1".into(),
                        port: addr_btn.port(),
                        use_tls: false,
                        nick: "testusr".into(),
                        join_on_invite_only: false,
                        channels: vec!["#BTN".into()],
                        reconnect_delay_secs: 1,
                        max_reconnect_delay_secs: 2,
                        ..Default::default()
                    },
                    IrcNetworkConfig {
                        name: "ptp".into(),
                        tracker_preset: Some("ptp".into()),
                        server: "127.0.0.1".into(),
                        port: addr_ptp.port(),
                        use_tls: false,
                        nick: "testusr2".into(),
                        join_on_invite_only: false,
                        channels: vec!["#PTP".into()],
                        reconnect_delay_secs: 1,
                        max_reconnect_delay_secs: 2,
                        ..Default::default()
                    },
                ],
                ..Default::default()
            },
            EventBus::default(),
        );
        let engine_ref = engine.clone();
        let cancel = CancellationToken::new();
        let cancel_run = cancel.clone();
        let task = tokio::spawn(async move { engine.run(cancel_run).await });

        let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
        loop {
            let snap = engine_ref.status_snapshot();
            let nets = snap["networks"].as_array().unwrap();
            if nets.len() == 2 && nets.iter().all(|n| n["connected"] == true) {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for connect"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        let err1 = engine_ref.send_irc_reply(
            "btn",
            "#BTN",
            vec!["unverified".into()],
            &[],
            EmailBridgeReplyProof {
                email_uid: 0,
                thread_id: "".into(),
                sender_email: "".into(),
            },
        );
        assert!(err1.is_err());
        assert!(engine_ref.is_network_kill_switched("btn"));
        assert!(!engine_ref.is_network_kill_switched("ptp"));
        assert!(!engine_ref.is_kill_switched());

        let _ = tokio::time::timeout(Duration::from_secs(2), srv_btn).await;
        let sent_btn = seen_btn_lines.lock().unwrap().clone();
        assert!(!sent_btn.iter().any(|l| l.starts_with("PRIVMSG #BTN")));
        assert!(sent_btn.iter().any(|l| l == "QUIT"));

        let ok_ptp = engine_ref.send_irc_reply(
            "ptp",
            "#PTP",
            vec!["verified reply".into()],
            &[],
            EmailBridgeReplyProof {
                email_uid: 7,
                thread_id: "tid-ptp".into(),
                sender_email: "owner@example.com".into(),
            },
        );
        assert_eq!(ok_ptp, Ok(1));

        let deadline2 = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            if seen_ptp_lines
                .lock()
                .unwrap()
                .iter()
                .any(|l| l == "PRIVMSG #PTP :verified reply")
            {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline2,
                "timed out waiting for PTP reply"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        cancel.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(3), task).await;
        let _ = tokio::time::timeout(Duration::from_secs(2), srv_ptp).await;
    }

    #[tokio::test]
    async fn channel_transcripts_capture_btn_announce_and_btn_chat() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let (r, mut w) = tokio::io::split(socket);
            let mut lines = BufReader::new(r).lines();

            while let Ok(Some(line)) = lines.next_line().await {
                if line.starts_with("USER ") {
                    w.write_all(b":irc.test 001 testusr :Welcome\r\n")
                        .await
                        .unwrap();
                    w.write_all(b":testusr!u@host JOIN :#BTN\r\n")
                        .await
                        .unwrap();
                    w.write_all(b":testusr!u@host JOIN :#BTN-Announce\r\n")
                        .await
                        .unwrap();
                    w.write_all(b":irc.test 332 testusr #BTN :Welcome to BroadcasTheNet\r\n")
                        .await
                        .unwrap();
                    w.write_all(
                        b":Barney!bot@irc.test PRIVMSG #BTN-Announce :NOW BROADCASTING! [ Show S01E01 720p WEB-DL ]\r\n",
                    )
                    .await
                    .unwrap();
                    w.write_all(b":alice!u@host PRIVMSG #BTN :hello everyone\r\n")
                        .await
                        .unwrap();
                    w.flush().await.unwrap();
                } else if line == "QUIT" {
                    break;
                }
            }
        });

        let events = EventBus::default();
        let mut rx = events.subscribe();
        let engine = RacerEngine::new(
            RacerConfig {
                listen_only: true,
                irc_networks: vec![IrcNetworkConfig {
                    name: "btn".into(),
                    tracker_preset: Some("btn".into()),
                    server: "127.0.0.1".into(),
                    port: addr.port(),
                    use_tls: false,
                    nick: "testusr".into(),
                    join_on_invite_only: false,
                    channels: vec!["#BTN-Announce".into(), "#BTN".into()],
                    announce_bot: Some("Barney".into()),
                    reconnect_delay_secs: 1,
                    max_reconnect_delay_secs: 2,
                    ..Default::default()
                }],
                ..Default::default()
            },
            events,
        );
        let engine_ref = engine.clone();
        let cancel = CancellationToken::new();
        let cancel_run = cancel.clone();
        let task = tokio::spawn(async move {
            let _ = engine.run(cancel_run).await;
        });

        let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
        loop {
            let snap = engine_ref.status_snapshot();
            let ann = snap["channel_transcripts"]["btn:#btn-announce"].as_array();
            let btn = snap["channel_transcripts"]["btn:#btn"].as_array();
            if ann.is_some_and(|a| a.iter().any(|l| l["sender"] == "Barney"))
                && btn.is_some_and(|a| {
                    a.iter().any(|l| l["kind"] == "topic")
                        && a.iter().any(|l| l["sender"] == "alice")
                })
            {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for transcripts: {snap}"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        tokio::time::sleep(Duration::from_millis(50)).await;
        while let Ok(ev) = rx.try_recv() {
            assert!(!matches!(ev, MonarrEvent::IrcMentioned { sender, .. } if sender == "Barney"));
        }

        cancel.cancel();
        let _ = task.await;
    }

    #[test]
    fn btn_irc_safety_guards_metadata_and_status_redaction_work() {
        assert!(is_forbidden_irc_invite("CableGuy", "ENTER #BTN-Announce"));
        assert!(is_forbidden_irc_invite("Barney", "IDENTIFY irckey=abc123"));
        assert!(!is_forbidden_irc_invite(
            "Barney",
            "ENTER #BTN-Announce nick key"
        ));
        assert!(is_blocked_btn_autojoin_channel("#btn-support"));
        assert!(!is_blocked_btn_autojoin_channel("#BTN-Announce"));
        assert!(is_blocked_btn_reply_target("#BTN-Support"));
        assert!(is_blocked_btn_reply_target("#BTN-Announce"));

        let g1 = IrcNickGuard::acquire("irc.broadcasthe.net", 6697, "monarr").unwrap();
        assert!(IrcNickGuard::acquire("IRC.BROADCASthe.NET", 6697, "Monarr").is_err());
        drop(g1);
        assert!(IrcNickGuard::acquire("irc.broadcasthe.net", 6697, "monarr").is_ok());

        let mut asm = BtnMultiLineAssembler::new();
        let net = IrcNetworkConfig {
            name: "btn".into(),
            tracker_preset: Some("btn".into()),
            ..Default::default()
        };
        assert!(asm
            .feed(
                &net,
                "NOW BROADCASTING! [ Dark.S01E01.1080p.WEB-DL.DDP5.1.Dual.Audio-NTb ]"
            )
            .is_empty());
        assert!(asm
            .feed(&net, "[ Title: Dark S01E01 ] [ Series: Dark ]")
            .is_empty());
        assert!(asm
            .feed(
                &net,
                "[ Episode ] [ Fasttorrent ] [ Foreign ] [ Dual Audio ] [ 1.45 GiB ] [ Uploader: BadGrp ] [ TVDB: 332179 ]"
            )
            .is_empty());
        let emitted = asm.feed(
            &net,
            "https://broadcasthe.net/torrents.php?id=100&action=download&torrentid=888999&authkey=sec&torrent_pass=tp",
        );
        assert_eq!(emitted.len(), 1);
        let meta = emitted[0].metadata.as_ref().unwrap();
        assert_eq!(meta.category.as_deref(), Some("Episode"));
        assert!(meta.fasttorrent);
        assert!(meta.foreign);
        assert!(meta.dual_audio);
        assert_eq!(meta.uploader.as_deref(), Some("BadGrp"));
        assert_eq!(meta.tvdb_id, Some(332179));

        assert!(!matches_btn_extended_filter(
            &emitted[0],
            &BtnExtendedFilter {
                except_uploaders: vec!["badgrp".into()],
                ..Default::default()
            }
        ));
        assert!(!matches_btn_extended_filter(
            &emitted[0],
            &BtnExtendedFilter {
                exclude_foreign: true,
                ..Default::default()
            }
        ));
        assert!(matches_btn_extended_filter(
            &emitted[0],
            &BtnExtendedFilter {
                require_dual_audio: true,
                fasttorrent_only: true,
                ..Default::default()
            }
        ));

        let eng = RacerEngine::new(RacerConfig::default(), EventBus::default());
        let mut with_secret = emitted[0].clone();
        with_secret.download_url =
            "https://broadcasthe.net/torrents.php?action=download&id=1&authkey=top_secret_auth&torrent_pass=top_secret_pass".into();
        eng.process_announce(with_secret);
        let snap = eng.status_snapshot().to_string();
        assert!(!snap.contains("top_secret_auth"));
        assert!(!snap.contains("top_secret_pass"));
    }

    #[tokio::test]
    async fn racer_fasttorrent_categories_hot_reload_and_delay_secs() {
        let events = EventBus::default();
        let mut rx = events.subscribe();
        let cfg = RacerConfig {
            listen_only: false,
            irc_networks: vec![],
            filters: vec![RacerFilterConfig {
                name: "ft-ep".into(),
                enabled: true,
                tracker: Some("btn".into()),
                title_regex: None,
                exclude_regex: None,
                min_size_mb: None,
                max_size_mb: None,
                freeleech_only: false,
                delay_secs: 1,
                category: Some("tv".into()),
                max_grabs_per_hour: None,
                except_uploaders: Vec::new(),
                exclude_foreign: false,
                require_dual_audio: false,
                fasttorrent_only: true,
                categories: vec!["Episode".into()],
            }],
            ..Default::default()
        };
        let eng = RacerEngine::new(cfg, events);

        let non_ft = IrcAnnounce {
            tracker: "btn".into(),
            title: "Show.S01E01.1080p.WEB-DL".into(),
            download_url: "https://tracker.test/dl/1.torrent".into(),
            size_bytes: 500 * 1024 * 1024,
            is_freeleech: false,
            metadata: Some(BtnAnnounceMetadata {
                category: Some("Episode".into()),
                fasttorrent: false,
                ..Default::default()
            }),
        };
        assert!(eng.process_announce(non_ft).is_none());

        let matching = IrcAnnounce {
            tracker: "btn".into(),
            title: "Show.S01E02.1080p.WEB-DL".into(),
            download_url: "https://tracker.test/dl/2.torrent".into(),
            size_bytes: 500 * 1024 * 1024,
            is_freeleech: false,
            metadata: Some(BtnAnnounceMetadata {
                category: Some("Episode".into()),
                fasttorrent: true,
                ..Default::default()
            }),
        };
        let matched = eng.process_announce(matching).unwrap();
        assert_eq!(matched.delay_secs, 1);
        assert!(rx.try_recv().is_err());

        let delayed_ev = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("delayed announce should emit")
            .unwrap();
        assert!(matches!(
            delayed_ev,
            MonarrEvent::ReleaseAnnounced { ref source, .. } if source == "racer:ft-ep"
        ));

        eng.set_filters(vec![RacerFilterConfig {
            name: "season-zero".into(),
            enabled: true,
            tracker: Some("btn".into()),
            title_regex: None,
            exclude_regex: None,
            min_size_mb: None,
            max_size_mb: None,
            freeleech_only: false,
            delay_secs: 0,
            category: None,
            max_grabs_per_hour: None,
            except_uploaders: Vec::new(),
            exclude_foreign: false,
            require_dual_audio: false,
            fasttorrent_only: false,
            categories: vec!["Season".into()],
        }]);
        let season = IrcAnnounce {
            tracker: "btn".into(),
            title: "Show.S02.1080p.WEB-DL".into(),
            download_url: "https://tracker.test/dl/3.torrent".into(),
            size_bytes: 2 * 1024 * 1024 * 1024,
            is_freeleech: false,
            metadata: Some(BtnAnnounceMetadata {
                category: Some("Season".into()),
                fasttorrent: false,
                ..Default::default()
            }),
        };
        let m2 = eng.process_announce(season).unwrap();
        assert_eq!(m2.filter_name, "season-zero");
        assert!(matches!(
            rx.try_recv().unwrap(),
            MonarrEvent::ReleaseAnnounced { ref source, .. } if source == "racer:season-zero"
        ));
        assert_eq!(eng.status_snapshot()["filter_count"], 1);
    }

    #[test]
    fn btn_multiline_parses_line3_size_unconditionally_and_caps_channel_history() {
        let mut asm = BtnMultiLineAssembler::new();
        let net = IrcNetworkConfig {
            name: "btn".into(),
            tracker_preset: Some("btn".into()),
            ..Default::default()
        };
        assert!(asm
            .feed(&net, "NOW BROADCASTING! [ Some.Show.S01E01.1080p ]")
            .is_empty());
        assert!(asm
            .feed(&net, "[ Title: Pilot ] [ Series: Some Show ]")
            .is_empty());
        assert!(asm.feed(&net, "[ 2026 ] [ 2.50 GiB ]").is_empty());
        let out = asm.feed(
            &net,
            "[ https://broadcasthe.net/torrents.php?action=download&id=881122 ]",
        );
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].size_bytes, (2.50 * 1024.0 * 1024.0 * 1024.0) as u64);

        let mut ring = ChannelHistoryRing::default();
        for i in 0..300 {
            ring.push(format!("user_{i}"), format!("msg {i}"));
        }
        assert_eq!(ring.entries.len(), MAX_CHANNEL_HISTORY_KEYS);
        assert!(ring.snapshot("user_0").is_empty());
        assert_eq!(ring.snapshot("user_299"), vec!["msg 299".to_string()]);
    }

    #[tokio::test]
    async fn irc_invite_handler_blocks_btn_support_and_strips_control_chars() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_c = Arc::clone(&seen);

        tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let (r, mut w) = tokio::io::split(socket);
            let mut lines = BufReader::new(r).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                seen_c.lock().unwrap().push(line.clone());
                if line.starts_with("USER ") {
                    w.write_all(b":irc.test 001 monarrbot :Welcome\r\n")
                        .await
                        .unwrap();
                    w.write_all(b":BroBot!b@h INVITE monarrbot :#BTN-Support\r\n")
                        .await
                        .unwrap();
                    w.write_all(b":CableGuy!c@h INVITE monarrbot :#BTN-Announce\r\n")
                        .await
                        .unwrap();
                    w.write_all(b":BroBot!b@h INVITE monarrbot :#BTN-Announce\r\n")
                        .await
                        .unwrap();
                    w.flush().await.unwrap();
                } else if line == "JOIN #BTN-Announce" {
                    break;
                }
            }
        });

        let cfg = RacerConfig {
            listen_only: true,
            irc_networks: vec![IrcNetworkConfig {
                name: "btn".into(),
                server: "127.0.0.1".into(),
                port: addr.port(),
                use_tls: false,
                nick: "monarrbot".into(),
                nickserv_password: Some(SecretString::new("pw\r\nPRIVMSG #evil :injected")),
                join_on_invite_only: true,
                channels: vec![],
                reconnect_delay_secs: 1,
                max_reconnect_delay_secs: 2,
                ..Default::default()
            }],
            ..Default::default()
        };
        let eng = RacerEngine::new(cfg, EventBus::default());
        let cancel = CancellationToken::new();
        let cancel_c = cancel.clone();
        let task = tokio::spawn(async move {
            let _ = eng.run(cancel_c).await;
        });

        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        loop {
            if seen
                .lock()
                .unwrap()
                .iter()
                .any(|l| l == "JOIN #BTN-Announce")
            {
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                panic!(
                    "timed out waiting for JOIN #BTN-Announce; seen={:?}",
                    *seen.lock().unwrap()
                );
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        cancel.cancel();
        let _ = task.await;

        let sent = seen.lock().unwrap().clone();
        assert!(!sent.iter().any(|l| l.contains("#BTN-Support")));
        assert!(!sent.iter().any(|l| l.starts_with("PRIVMSG #evil")));
        assert!(sent
            .iter()
            .any(|l| l == "PRIVMSG NickServ :IDENTIFY pwPRIVMSG #evil :injected"));
    }

    #[test]
    fn f044_rejects_non_release_notices_non_torrent_urls_and_chat_while_parsing_valid_releases() {
        let btn_net = IrcNetworkConfig {
            name: "btn".into(),
            tracker_preset: Some("btn".into()),
            ..Default::default()
        };
        let ptp_net = IrcNetworkConfig {
            name: "ptp".into(),
            tracker_preset: Some("ptp".into()),
            ..Default::default()
        };
        let generic_net = IrcNetworkConfig {
            name: "hdbits".into(),
            tracker_preset: Some("generic".into()),
            ..Default::default()
        };

        let bad_lines = [
            "NEW REQUEST! | Severance S03 | 2026 | https://broadcasthe.net/requests.php?action=view&id=1234",
            "FILLED REQUEST: Movie [2025] Freeleech https://passthepopcorn.me/requests.php?id=5678",
            "NEW COLLAGE: Sci-Fi Classics [FL] https://passthepopcorn.me/collages.php?id=99",
            "FORUM: Rules Update Freeleech https://broadcasthe.net/forums.php?action=viewthread&threadid=42",
            "Check profile https://broadcasthe.net/user.php?id=777",
            "Wiki guide https://broadcasthe.net/wiki.php?action=article&id=12",
            "Show Name | 2026 | random chat with 4-digit year and no torrent url",
            "hey everyone is freeleech active right now?",
            "check out this video https://example.com/news Freeleech",
        ];

        let mut asm = BtnMultiLineAssembler::new();
        for line in bad_lines {
            assert!(
                asm.feed(&btn_net, line).is_empty(),
                "BTN assembler should reject non-release line: {line}"
            );
            assert!(
                parse_announce_for_network(&btn_net, line).is_none(),
                "BTN parser should reject non-release line: {line}"
            );
            assert!(
                parse_announce_for_network(&ptp_net, line).is_none(),
                "PTP parser should reject non-release line: {line}"
            );
            assert!(
                parse_announce_for_network(&generic_net, line).is_none(),
                "Generic parser should reject non-release line: {line}"
            );
            assert!(
                parse_announce_body("custom", line, None).is_none(),
                "parse_announce_body should reject non-release line: {line}"
            );
        }

        let valid_btn = "Abbott Elementary | S06E07 | Abbott.Elementary.S06E07.1080p.WEB-DL-NTb | 1.80 GiB | https://broadcasthe.net/torrents.php?id=500&torrentid=991122";
        let btn_ann = parse_announce_for_network(&btn_net, valid_btn).unwrap();
        assert_eq!(btn_ann.download_url, "irc://btn/torrent/991122");
        assert!(btn_ann.is_freeleech);

        let valid_ptp_fl = "Heat [1995] - H.264 / MKV / BluRay / 1080p - Freeleech - https://passthepopcorn.me/torrents.php?id=100&torrentid=2001 - 12.5 GiB";
        let ptp_fl = parse_announce_for_network(&ptp_net, valid_ptp_fl).unwrap();
        assert_eq!(ptp_fl.download_url, "irc://ptp/torrent/2001");
        assert!(ptp_fl.is_freeleech);

        let valid_ptp_non_fl = "Heat [1995] - H.264 / MKV / BluRay / 1080p - https://passthepopcorn.me/torrents.php?id=100&torrentid=2002 - 12.5 GiB";
        let ptp_non_fl = parse_announce_for_network(&ptp_net, valid_ptp_non_fl).unwrap();
        assert_eq!(ptp_non_fl.download_url, "irc://ptp/torrent/2002");
        assert!(!ptp_non_fl.is_freeleech);

        let defs = shared_definitions();
        assert!(!is_announce_sender_allowed(
            &btn_net,
            defs.get("btn"),
            &[],
            "alice"
        ));
        assert!(is_announce_sender_allowed(
            &btn_net,
            defs.get("btn"),
            &[],
            "Barney"
        ));
        assert!(!is_announce_sender_allowed(
            &ptp_net,
            defs.get("ptp"),
            &[],
            "random_user"
        ));
        assert!(is_announce_sender_allowed(
            &ptp_net,
            defs.get("ptp"),
            &[],
            "Hummingbird"
        ));
        let bhd_net = IrcNetworkConfig {
            name: "bhd".into(),
            tracker_preset: Some("bhd".into()),
            ..Default::default()
        };
        assert!(!is_announce_sender_allowed(
            &bhd_net,
            defs.get("bhd"),
            &[],
            "chat_user"
        ));
        assert!(is_announce_sender_allowed(
            &bhd_net,
            defs.get("bhd"),
            &[],
            "BHD"
        ));
    }

    #[tokio::test]
    async fn f044_live_irc_with_unset_announce_bot_ignores_user_chat_and_requests() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let (r, mut w) = tokio::io::split(socket);
            let mut lines = BufReader::new(r).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if line.starts_with("USER ") {
                    w.write_all(b":irc.test 001 monarr :Welcome\r\n")
                        .await
                        .unwrap();
                    w.write_all(b":monarr!u@h JOIN :#BTN-Announce\r\n")
                        .await
                        .unwrap();
                    w.write_all(
                        b":alice!u@h PRIVMSG #BTN-Announce :Show.S01E01.1080p | https://broadcasthe.net/torrents.php?id=1&torrentid=11111\r\n",
                    )
                    .await
                    .unwrap();
                    w.write_all(
                        b":Barney!b@h PRIVMSG #BTN-Announce :NEW REQUEST! | Show S02 | 2026 | https://broadcasthe.net/requests.php?id=22222\r\n",
                    )
                    .await
                    .unwrap();
                    w.write_all(
                        b":Barney!b@h PRIVMSG #BTN-Announce :Valid.Show.S01E02.1080p.WEB-DL-NTb | 1.2 GiB | https://broadcasthe.net/torrents.php?id=2&torrentid=33333\r\n",
                    )
                    .await
                    .unwrap();
                    w.flush().await.unwrap();
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        });

        let events = EventBus::default();
        let mut rx = events.subscribe();
        let cfg = RacerConfig {
            listen_only: true,
            irc_networks: vec![IrcNetworkConfig {
                name: "btn".into(),
                tracker_preset: Some("btn".into()),
                server: "127.0.0.1".into(),
                port: addr.port(),
                use_tls: false,
                nick: "monarr".into(),
                channels: vec!["#BTN-Announce".into()],
                announce_bot: None,
                reconnect_delay_secs: 1,
                max_reconnect_delay_secs: 2,
                ..Default::default()
            }],
            ..Default::default()
        };
        let eng = RacerEngine::new(cfg, events);
        let cancel = CancellationToken::new();
        let cancel_c = cancel.clone();
        let task = tokio::spawn(async move {
            let _ = eng.run(cancel_c).await;
        });

        let mut got = None;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while got.is_none() {
            let ev = tokio::time::timeout_at(deadline, rx.recv())
                .await
                .expect("expected valid Barney release")
                .unwrap();
            if let MonarrEvent::ReleaseAnnounced {
                title,
                download_url,
                is_freeleech,
                ..
            } = ev
            {
                got = Some((title, download_url, is_freeleech));
            }
        }
        let (title, download_url, is_freeleech) = got.unwrap();
        assert_eq!(title, "Valid.Show.S01E02.1080p.WEB-DL-NTb");
        assert_eq!(download_url, "irc://btn/torrent/33333");
        assert!(is_freeleech);
        tokio::time::sleep(Duration::from_millis(50)).await;
        while let Ok(ev) = rx.try_recv() {
            assert!(!matches!(ev, MonarrEvent::ReleaseAnnounced { .. }));
        }
        cancel.cancel();
        let _ = task.await;
    }

    #[tokio::test]
    async fn sasl_waits_for_903_before_cap_end_and_handles_904_and_cap_nak_and_external() {
        let listener_ok = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr_ok = listener_ok.local_addr().unwrap();
        let seen_ok = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_ok_clone = Arc::clone(&seen_ok);

        let srv_ok = tokio::spawn(async move {
            let (socket, _) = listener_ok.accept().await.unwrap();
            let (r, mut w) = tokio::io::split(socket);
            let mut lines = BufReader::new(r).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                seen_ok_clone.lock().unwrap().push(line.clone());
                if line == "CAP REQ :sasl" {
                    w.write_all(b":irc.test CAP * ACK :sasl\r\n").await.unwrap();
                    w.flush().await.unwrap();
                } else if line == "AUTHENTICATE PLAIN" {
                    w.write_all(b"AUTHENTICATE +\r\n").await.unwrap();
                    w.flush().await.unwrap();
                } else if line.starts_with("AUTHENTICATE ") && line != "AUTHENTICATE PLAIN" {
                    w.write_all(b":irc.test 903 nick :SASL authentication successful\r\n")
                        .await
                        .unwrap();
                    w.flush().await.unwrap();
                } else if line == "CAP END" {
                    w.write_all(b":irc.test 001 nick :Welcome\r\n")
                        .await
                        .unwrap();
                    w.flush().await.unwrap();
                } else if line == "QUIT" {
                    break;
                }
            }
        });

        let eng_ok = RacerEngine::new(
            RacerConfig {
                listen_only: true,
                irc_networks: vec![IrcNetworkConfig {
                    name: "sasl_ok".into(),
                    server: "127.0.0.1".into(),
                    port: addr_ok.port(),
                    use_tls: false,
                    nick: "nick".into(),
                    sasl_username: Some("u1".into()),
                    sasl_password: Some(SecretString::new("p1")),
                    join_on_invite_only: false,
                    channels: vec!["#chan secretkey".into()],
                    reconnect_delay_secs: 1,
                    max_reconnect_delay_secs: 2,
                    ..Default::default()
                }],
                ..Default::default()
            },
            EventBus::default(),
        );
        let cancel_ok = CancellationToken::new();
        let eng_ok_ref = eng_ok.clone();
        let c_ok = cancel_ok.clone();
        let t_ok = tokio::spawn(async move { eng_ok.run(c_ok).await });

        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        loop {
            if seen_ok
                .lock()
                .unwrap()
                .iter()
                .any(|l| l == "JOIN #chan secretkey")
            {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for SASL 903 JOIN"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(
            eng_ok_ref.status_snapshot()["networks"][0]["connected"],
            true
        );
        let lines_ok = seen_ok.lock().unwrap().clone();
        let auth_pos = lines_ok
            .iter()
            .position(|l| l.starts_with("AUTHENTICATE ") && l != "AUTHENTICATE PLAIN")
            .unwrap();
        let cap_end_pos = lines_ok.iter().position(|l| l == "CAP END").unwrap();
        let join_pos = lines_ok
            .iter()
            .position(|l| l == "JOIN #chan secretkey")
            .unwrap();
        assert!(auth_pos < cap_end_pos && cap_end_pos < join_pos);
        cancel_ok.cancel();
        let _ = t_ok.await;
        let _ = srv_ok.await;

        // 2) SASL 904 fail
        let listener_fail = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr_fail = listener_fail.local_addr().unwrap();
        let seen_fail = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_fail_clone = Arc::clone(&seen_fail);

        let srv_fail = tokio::spawn(async move {
            let (socket, _) = listener_fail.accept().await.unwrap();
            let (r, mut w) = tokio::io::split(socket);
            let mut lines = BufReader::new(r).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                seen_fail_clone.lock().unwrap().push(line.clone());
                if line == "CAP REQ :sasl" {
                    w.write_all(b":irc.test CAP * ACK :sasl\r\n").await.unwrap();
                    w.flush().await.unwrap();
                } else if line == "AUTHENTICATE PLAIN" {
                    w.write_all(b"AUTHENTICATE +\r\n").await.unwrap();
                    w.flush().await.unwrap();
                } else if line.starts_with("AUTHENTICATE ") && line != "AUTHENTICATE PLAIN" {
                    w.write_all(b":irc.test 904 nick :SASL authentication failed\r\n")
                        .await
                        .unwrap();
                    w.flush().await.unwrap();
                } else if line == "QUIT" {
                    break;
                }
            }
        });

        let eng_fail = RacerEngine::new(
            RacerConfig {
                listen_only: true,
                irc_networks: vec![IrcNetworkConfig {
                    name: "sasl_fail".into(),
                    server: "127.0.0.1".into(),
                    port: addr_fail.port(),
                    use_tls: false,
                    nick: "nick".into(),
                    sasl_username: Some("u1".into()),
                    sasl_password: Some(SecretString::new("bad")),
                    join_on_invite_only: false,
                    channels: vec!["#chan".into()],
                    reconnect_delay_secs: 5,
                    max_reconnect_delay_secs: 5,
                    ..Default::default()
                }],
                ..Default::default()
            },
            EventBus::default(),
        );
        let cancel_fail = CancellationToken::new();
        let eng_fail_ref = eng_fail.clone();
        let c_fail = cancel_fail.clone();
        let t_fail = tokio::spawn(async move { eng_fail.run(c_fail).await });

        let deadline2 = tokio::time::Instant::now() + Duration::from_secs(3);
        loop {
            if seen_fail.lock().unwrap().iter().any(|l| l == "QUIT") {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline2,
                "timed out waiting for SASL 904 QUIT"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let snap_fail = eng_fail_ref.status_snapshot();
        assert!(snap_fail["networks"][0]["last_error"]
            .as_str()
            .unwrap_or("")
            .contains("904"));
        let lines_fail = seen_fail.lock().unwrap().clone();
        assert!(!lines_fail.iter().any(|l| l == "CAP END"));
        assert!(!lines_fail.iter().any(|l| l.starts_with("JOIN ")));
        cancel_fail.cancel();
        let _ = t_fail.await;
        let _ = srv_fail.await;

        // 3) CAP * NAK
        let listener_nak = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr_nak = listener_nak.local_addr().unwrap();
        let seen_nak = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_nak_clone = Arc::clone(&seen_nak);

        let srv_nak = tokio::spawn(async move {
            let (socket, _) = listener_nak.accept().await.unwrap();
            let (r, mut w) = tokio::io::split(socket);
            let mut lines = BufReader::new(r).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                seen_nak_clone.lock().unwrap().push(line.clone());
                if line == "CAP REQ :sasl" {
                    w.write_all(b":irc.test CAP * NAK :sasl\r\n").await.unwrap();
                    w.flush().await.unwrap();
                } else if line == "CAP END" {
                    w.write_all(b":irc.test 001 nick :Welcome\r\n")
                        .await
                        .unwrap();
                    w.flush().await.unwrap();
                } else if line == "QUIT" {
                    break;
                }
            }
        });

        let eng_nak = RacerEngine::new(
            RacerConfig {
                listen_only: true,
                irc_networks: vec![IrcNetworkConfig {
                    name: "sasl_nak".into(),
                    server: "127.0.0.1".into(),
                    port: addr_nak.port(),
                    use_tls: false,
                    nick: "nick".into(),
                    sasl_username: Some("u1".into()),
                    sasl_password: Some(SecretString::new("p1")),
                    join_on_invite_only: false,
                    channels: vec!["#chan".into()],
                    reconnect_delay_secs: 1,
                    max_reconnect_delay_secs: 2,
                    ..Default::default()
                }],
                ..Default::default()
            },
            EventBus::default(),
        );
        let cancel_nak = CancellationToken::new();
        let c_nak = cancel_nak.clone();
        let t_nak = tokio::spawn(async move { eng_nak.run(c_nak).await });

        let deadline3 = tokio::time::Instant::now() + Duration::from_secs(3);
        loop {
            if seen_nak.lock().unwrap().iter().any(|l| l == "JOIN #chan") {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline3,
                "timed out waiting for CAP NAK JOIN"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(seen_nak.lock().unwrap().iter().any(|l| l == "CAP END"));
        cancel_nak.cancel();
        let _ = t_nak.await;
        let _ = srv_nak.await;

        // 4) SASL EXTERNAL via supervisor
        let listener_ext = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr_ext = listener_ext.local_addr().unwrap();
        let seen_ext = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_ext_clone = Arc::clone(&seen_ext);
        let srv_ext = tokio::spawn(async move {
            let (socket, _) = listener_ext.accept().await.unwrap();
            let (r, mut w) = tokio::io::split(socket);
            let mut lines = BufReader::new(r).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                seen_ext_clone.lock().unwrap().push(line.clone());
                if line == "CAP REQ :sasl" {
                    w.write_all(b":irc.test CAP * ACK :sasl\r\n").await.unwrap();
                    w.flush().await.unwrap();
                } else if line == "AUTHENTICATE EXTERNAL" {
                    w.write_all(b"AUTHENTICATE +\r\n").await.unwrap();
                    w.flush().await.unwrap();
                } else if line == "AUTHENTICATE +" {
                    w.write_all(b":irc.test 903 nick :SASL EXTERNAL ok\r\n")
                        .await
                        .unwrap();
                    w.flush().await.unwrap();
                } else if line == "CAP END" {
                    w.write_all(b":irc.test 001 nick :Welcome\r\n")
                        .await
                        .unwrap();
                    w.flush().await.unwrap();
                } else if line == "QUIT" {
                    break;
                }
            }
        });
        let eng_ext = RacerEngine::new(RacerConfig::default(), EventBus::default());
        let cancel_ext = CancellationToken::new();
        let sup = eng_ext.build_supervisor(cancel_ext.clone());
        let mut spec = SupervisedNetworkSpec::from_config(IrcNetworkConfig {
            name: "ext_net".into(),
            server: "127.0.0.1".into(),
            port: addr_ext.port(),
            use_tls: false,
            nick: "nick".into(),
            channels: vec!["#ext".into()],
            reconnect_delay_secs: 1,
            max_reconnect_delay_secs: 2,
            ..Default::default()
        });
        spec.sasl_mechanism = SaslMechanism::External;
        sup.reconcile(vec![spec]).await;

        let deadline4 = tokio::time::Instant::now() + Duration::from_secs(3);
        loop {
            if seen_ext.lock().unwrap().iter().any(|l| l == "JOIN #ext") {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline4,
                "timed out waiting for SASL EXTERNAL JOIN"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(seen_ext
            .lock()
            .unwrap()
            .iter()
            .any(|l| l == "AUTHENTICATE EXTERNAL"));
        sup.stop_all().await;
        cancel_ext.cancel();
        let _ = srv_ext.await;
    }

    struct MockNotifSink(Arc<Mutex<Vec<RacerWebhookDispatch>>>);

    #[async_trait]
    impl RacerNotificationSink for MockNotifSink {
        async fn dispatch_webhook(&self, req: RacerWebhookDispatch) -> Result<()> {
            self.0.lock().unwrap().push(req);
            Ok(())
        }
    }

    struct MockCrossSeedSink(Arc<Mutex<Vec<RacerCrossSeedRequest>>>);

    #[async_trait]
    impl RacerCrossSeedSink for MockCrossSeedSink {
        async fn trigger_cross_seed(&self, req: RacerCrossSeedRequest) -> Result<Value> {
            self.0.lock().unwrap().push(req);
            Ok(json!({ "matched": true }))
        }
    }

    #[tokio::test]
    async fn action_pipeline_runs_webhook_external_arr_cross_seed_and_emits_events() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let arr_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let arr_addr = arr_listener.local_addr().unwrap();
        let seen_arr = Arc::new(Mutex::new(String::new()));
        let seen_arr_c = Arc::clone(&seen_arr);
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = arr_listener.accept().await {
                let mut all = Vec::new();
                let mut buf = [0u8; 4096];
                for _ in 0..4 {
                    match tokio::time::timeout(Duration::from_millis(50), sock.read(&mut buf)).await
                    {
                        Ok(Ok(0)) | Err(_) => break,
                        Ok(Ok(n)) => {
                            all.extend_from_slice(&buf[..n]);
                            if all.windows(4).any(|w| w == b"\r\n\r\n")
                                && String::from_utf8_lossy(&all).contains("downloadUrl")
                            {
                                break;
                            }
                        }
                        Ok(Err(_)) => break,
                    }
                }
                *seen_arr_c.lock().unwrap() = String::from_utf8_lossy(&all).to_string();
                let body = r#"{"approved":true,"rejected":false,"rejections":[]}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.flush().await;
            }
        });

        let notif_log = Arc::new(Mutex::new(Vec::new()));
        let cs_log = Arc::new(Mutex::new(Vec::new()));
        let cache = Arc::new(AnnounceSecretCache::new());
        let secrets = Arc::new(InMemorySecretProvider::new());
        secrets.set("ptp.authkey", "ak_ext");
        secrets.set("ptp.passkey", "pk_ext");
        secrets.set("racer.action.a-arr.api_key", "RADARR_API_SECRET");

        let resolver: Arc<dyn AnnounceDownloadResolver> = Arc::new(
            RacerAnnounceResolver::new(Arc::clone(&cache), HttpClientPool::new().unwrap())
                .with_secret_provider(secrets.clone())
                .with_allow_private_urls(true),
        );
        let events = EventBus::default();
        let mut rx = events.subscribe();

        let db = Arc::new(Database::open_in_memory().unwrap());
        let store = Arc::new(RacerStore::new(Arc::clone(&db)));
        store
            .upsert_filter(&monarr_db::RacerFilterRow {
                id: "f-multi".into(),
                name: "multi-chain".into(),
                enabled: true,
                priority: 1,
                filter_json: json!({ "name": "multi-chain", "enabled": true }),
                updated_at: Utc::now(),
            })
            .await
            .unwrap();
        let ann_row = RacerAnnounceRow {
            id: "ann-multi-1".into(),
            network_id: Some("ptp".into()),
            tracker_key: "ptp".into(),
            channel: "#ptp-announce".into(),
            sender: "Hummingbird".into(),
            title: "Heat.1995.1080p.BluRay".into(),
            category: Some("Movie".into()),
            size_bytes: 12_000_000_000,
            is_freeleech: true,
            is_fasttorrent: false,
            uploader: None,
            info_hash: Some("abcdef0123456789abcdef0123456789abcdef01".into()),
            download_locator: "irc://ptp/torrent/9001".into(),
            matched_filter_id: Some("f-multi".into()),
            matched_filter_name: Some("multi-chain".into()),
            decision: "matched".into(),
            rejection_reason: None,
            action_summary: Vec::new(),
            created_at: Utc::now(),
        };
        store
            .insert_announce_and_prune(&ann_row, 2000)
            .await
            .unwrap();

        let exec = ActionExecutor::new(ActionExecutionDeps {
            resolver: Some(resolver),
            transfer_backend: None,
            free_space_provider: None,
            notification_sink: Some(Arc::new(MockNotifSink(Arc::clone(&notif_log)))),
            cross_seed_sink: Some(Arc::new(MockCrossSeedSink(Arc::clone(&cs_log)))),
            secret_provider: Some(secrets),
            store: Some(Arc::clone(&store)),
            http: HttpClientPool::new().unwrap(),
            events: events.clone(),
            ..Default::default()
        });

        let actions = vec![
            RacerActionRow {
                id: "a-wh".into(),
                filter_id: "f-multi".into(),
                name: "discord".into(),
                action_type: "webhook".into(),
                enabled: true,
                priority: 1,
                continue_on_error: true,
                delay_secs: 0,
                max_grabs_per_hour: None,
                retry_max: 0,
                retry_backoff_secs: 5,
                config_json: json!({
                    "channel_ids": ["ch-1"],
                    "payload_template": "{\"msg\":\"{{.TorrentName}} on {{.Indexer}}\"}"
                }),
                updated_at: Utc::now(),
            },
            RacerActionRow {
                id: "a-arr".into(),
                filter_id: "f-multi".into(),
                name: "radarr".into(),
                action_type: "external_arr".into(),
                enabled: true,
                priority: 2,
                continue_on_error: true,
                delay_secs: 0,
                max_grabs_per_hour: None,
                retry_max: 0,
                retry_backoff_secs: 5,
                config_json: json!({
                    "app_kind": "radarr",
                    "base_url": format!("http://127.0.0.1:{}", arr_addr.port()),
                    "vault_api_key": "racer.action.a-arr.api_key",
                    "allow_private_url": true
                }),
                updated_at: Utc::now(),
            },
            RacerActionRow {
                id: "a-cs".into(),
                filter_id: "f-multi".into(),
                name: "crossseed".into(),
                action_type: "cross_seed".into(),
                enabled: true,
                priority: 3,
                continue_on_error: true,
                delay_secs: 0,
                max_grabs_per_hour: None,
                retry_max: 0,
                retry_backoff_secs: 5,
                config_json: json!({ "mode": "in_process", "dry_run": true }),
                updated_at: Utc::now(),
            },
        ];

        let summaries = exec
            .execute_job(ActionJob {
                announce_id: "ann-multi-1".into(),
                tracker_key: "ptp".into(),
                filter_id: "f-multi".into(),
                filter_name: "multi-chain".into(),
                announce: IrcAnnounce {
                    tracker: "ptp".into(),
                    title: "Heat.1995.1080p.BluRay".into(),
                    download_url: "irc://ptp/torrent/9001".into(),
                    size_bytes: 12_000_000_000,
                    is_freeleech: true,
                    metadata: Some(AnnounceMetadata {
                        category: Some("Movie".into()),
                        info_hash: Some("abcdef0123456789abcdef0123456789abcdef01".into()),
                        ..Default::default()
                    }),
                },
                actions,
                dry_run: false,
            })
            .await;

        assert_eq!(summaries.len(), 3);
        assert!(
            summaries.iter().all(|s| s.status == "succeeded"),
            "unexpected action summaries: {summaries:?}"
        );
        assert_eq!(notif_log.lock().unwrap().len(), 1);
        assert_eq!(
            notif_log.lock().unwrap()[0]
                .payload_override
                .as_ref()
                .unwrap()["msg"],
            "Heat.1995.1080p.BluRay on ptp"
        );
        let arr_req = seen_arr.lock().unwrap().clone();
        assert!(
            arr_req.contains("X-Api-Key: RADARR_API_SECRET")
                || arr_req
                    .to_ascii_lowercase()
                    .contains("x-api-key: radarr_api_secret")
        );
        assert!(arr_req.contains("authkey=ak_ext"));
        assert_eq!(cs_log.lock().unwrap().len(), 1);
        assert!(cs_log.lock().unwrap()[0].dry_run);

        let updated = store.get_announce("ann-multi-1").await.unwrap().unwrap();
        assert_eq!(updated.action_summary.len(), 3);

        let mut action_events = 0usize;
        while let Ok(ev) = rx.try_recv() {
            if matches!(ev, MonarrEvent::RacerActionExecuted { .. }) {
                action_events += 1;
            }
        }
        assert_eq!(action_events, 3);
    }

    #[tokio::test]
    async fn resolver_enforces_btn_snatch_guard_json_rpc_hash_and_payload_safety() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let db = Arc::new(Database::open_in_memory().unwrap());
        db.upsert_tracker_snatch(&monarr_db::TrackerSnatchRecord {
            tracker_domain: "broadcasthe.net".into(),
            torrent_id: Some("7777".into()),
            info_hash: "0123456789abcdef0123456789abcdef01234567".into(),
            release_title: "Already.Snatched.S01E01".into(),
            size_bytes: 1000,
            release_kind: "episode".into(),
            origin: "btn".into(),
            snatched_at: Utc::now(),
            seed_time_secs: 0,
            uploaded_bytes: 0,
            downloaded_bytes: 0,
            hnr_active: false,
            satisfied: true,
        })
        .await
        .unwrap();

        let rpc_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let rpc_addr = rpc_listener.local_addr().unwrap();
        tokio::spawn(async move {
            for idx in 0..3 {
                if let Ok((mut sock, _)) = rpc_listener.accept().await {
                    let mut buf = [0u8; 2048];
                    let _ = sock.read(&mut buf).await;
                    let req_txt = String::from_utf8_lossy(&buf);
                    if req_txt.contains("POST ") {
                        let dl = format!(
                            "http://127.0.0.1:{}/torrents.php?action=download&id=8888",
                            rpc_addr.port()
                        );
                        let body = json!({
                            "result": { "torrents": { "8888": { "DownloadURL": dl } } },
                            "error": null,
                            "id": "1"
                        })
                        .to_string();
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else if idx == 1 {
                        // Return HTML login page (must be rejected)
                        let html = "<!DOCTYPE html><html><body>Login</body></html>";
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            html.len(),
                            html
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else {
                        // Return valid bencoded torrent
                        let tor = b"d8:announce4:test4:infod4:name1:ae";
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/x-bittorrent\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            tor.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                        let _ = sock.write_all(tor).await;
                    }
                }
            }
        });

        let secrets = Arc::new(InMemorySecretProvider::new());
        secrets.set("btn.api_key", "btn_rpc_key");
        secrets.set(
            "custom.hash_download_url_template",
            "https://custom.test/dl/{hash}?passkey={passkey}",
        );
        secrets.set("custom.passkey", "pk_custom");

        let resolver = RacerAnnounceResolver::new(
            Arc::new(AnnounceSecretCache::new()),
            HttpClientPool::new().unwrap(),
        )
        .with_db(Arc::clone(&db))
        .with_secret_provider(secrets)
        .with_allow_private_urls(true)
        .with_btn_rpc_endpoint(format!("http://127.0.0.1:{}/", rpc_addr.port()));

        // 1) Already snatched BTN torrent must abort immediately (rules.php 1.11)
        let snatch_err = resolver
            .resolve_announced_download_url("irc://btn/torrent/7777")
            .await
            .unwrap_err();
        assert!(matches!(snatch_err, MonarrError::Policy(_)));

        // 2) New BTN torrent resolves via JSON-RPC and rejects HTML login response cleanly
        let html_err = resolver
            .fetch_announced_torrent_bytes("irc://btn/torrent/8888", DEFAULT_MAX_TORRENT_BYTES)
            .await
            .unwrap_err();
        assert!(matches!(html_err, MonarrError::Parse(_)));

        // 3) Hash locator resolution
        let hash_spec = resolver
            .resolve_announced_download_url(
                "irc://custom/hash/AABBCCDDEEFF00112233445566778899AABBCCDD",
            )
            .await
            .unwrap();
        assert_eq!(
            hash_spec.download_url.expose_secret(),
            "https://custom.test/dl/aabbccddeeff00112233445566778899aabbccdd?passkey=pk_custom"
        );
    }

    #[tokio::test]
    async fn engine_reload_from_store_and_toml_migration_work() {
        let db = Arc::new(Database::open_in_memory().unwrap());
        let vault = Arc::new(SecretVault::ephemeral());
        let store = Arc::new(RacerStore::with_vault(Arc::clone(&db), Arc::clone(&vault)));

        let migrated = store
            .migrate_toml_networks_if_empty(&[IrcNetworkConfig {
                name: "ptp".into(),
                tracker_preset: Some("ptp".into()),
                server: "irc.passthepopcorn.me".into(),
                port: 7000,
                use_tls: true,
                nick: "monarr".into(),
                nickserv_password: Some(SecretString::new("TOML_NS_SECRET")),
                channels: vec!["#ptp-announce".into()],
                announce_bot: Some("Hummingbird".into()),
                ..Default::default()
            }])
            .await
            .unwrap();
        assert_eq!(migrated, 1);
        // Second call is a no-op
        assert_eq!(
            store
                .migrate_toml_networks_if_empty(&[IrcNetworkConfig::default()])
                .await
                .unwrap(),
            0
        );

        store.set_listen_only(false).await.unwrap();
        store
            .upsert_filter(&monarr_db::RacerFilterRow {
                id: "f-db".into(),
                name: "DB-Filter".into(),
                enabled: true,
                priority: 1,
                filter_json: json!({
                    "name": "DB-Filter",
                    "enabled": true,
                    "resolutions": ["1080p"],
                    "dedup_window_hours": 12
                }),
                updated_at: Utc::now(),
            })
            .await
            .unwrap();

        let events = EventBus::default();
        let mut rx = events.subscribe();
        let eng = RacerEngine::new(RacerConfig::default(), events);
        eng.attach_store(store);
        eng.reload_from_store().await.unwrap();
        assert!(!eng.is_listen_only());

        // Emits IrcConnectionChanged cleanly
        let sup = eng.build_supervisor(CancellationToken::new());
        let _ = sup;
        <RacerEngine as IrcHost>::emit_connection_changed(&eng, "n1", "ptp", true, None);
        let ev = rx.try_recv().unwrap();
        assert!(matches!(
            ev,
            MonarrEvent::IrcConnectionChanged {
                connected: true,
                ..
            }
        ));

        // Duplicate suppression inside dedup_window_hours
        let ann = IrcAnnounce {
            tracker: "ptp".into(),
            title: "Movie.2025.1080p.BluRay".into(),
            download_url: "irc://ptp/torrent/42".into(),
            size_bytes: 1_000_000_000,
            is_freeleech: true,
            metadata: None,
        };
        assert!(eng.process_announce(ann.clone()).is_some());
        assert!(eng.process_announce(ann).is_none());
    }

    #[derive(Clone, Default)]
    struct WarnCaptureSubscriber {
        warns: Arc<Mutex<Vec<String>>>,
    }

    impl WarnCaptureSubscriber {
        fn snapshot(&self) -> Vec<String> {
            self.warns.lock().unwrap_or_else(|e| e.into_inner()).clone()
        }
    }

    struct FieldConcatVisitor(String);

    impl tracing::field::Visit for FieldConcatVisitor {
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            if !self.0.is_empty() {
                self.0.push(' ');
            }
            self.0.push_str(&format!("{}={:?}", field.name(), value));
        }
    }

    impl tracing::Subscriber for WarnCaptureSubscriber {
        fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
            *metadata.level() <= tracing::Level::WARN
        }

        fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }

        fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

        fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

        fn event(&self, event: &tracing::Event<'_>) {
            if *event.metadata().level() <= tracing::Level::WARN {
                let mut visitor = FieldConcatVisitor(String::new());
                event.record(&mut visitor);
                self.warns
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(visitor.0);
            }
        }

        fn enter(&self, _span: &tracing::span::Id) {}

        fn exit(&self, _span: &tracing::span::Id) {}
    }

    async fn read_line_with_timeout<R: AsyncBufReadExt + Unpin>(
        lines: &mut tokio::io::Lines<R>,
        timeout: Duration,
    ) -> String {
        tokio::time::timeout(timeout, lines.next_line())
            .await
            .expect("timed out reading IRC client line")
            .expect("stream read error")
            .expect("unexpected EOF from IRC client")
    }

    async fn spawn_duplex_irc_session(
        net_cfg: IrcNetworkConfig,
    ) -> (
        Arc<RacerEngine>,
        WarnCaptureSubscriber,
        CancellationToken,
        tokio::task::JoinHandle<std::result::Result<(), String>>,
        tokio::io::Lines<BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>>,
        tokio::io::WriteHalf<tokio::io::DuplexStream>,
    ) {
        use tracing::instrument::WithSubscriber;

        let eng = Arc::new(RacerEngine::new(
            RacerConfig {
                listen_only: true,
                irc_networks: vec![net_cfg.clone()],
                ..Default::default()
            },
            EventBus::default(),
        ));
        let host: Arc<dyn crate::irc::IrcHost> = eng.clone();
        let spec = SupervisedNetworkSpec::from_config(net_cfg);
        let cancel = CancellationToken::new();
        let (client_stream, server_stream) = tokio::io::duplex(8192);
        let warns = WarnCaptureSubscriber::default();
        let warns_dispatch = tracing::Dispatch::new(warns.clone());

        let io_cancel = cancel.clone();
        let io_task = tokio::spawn(
            async move { crate::irc::handle_irc_io(client_stream, &spec, &host, &io_cancel).await }
                .with_subscriber(warns_dispatch),
        );

        let (srv_r, srv_w) = tokio::io::split(server_stream);
        let mut srv_lines = BufReader::new(srv_r).lines();

        assert_eq!(
            read_line_with_timeout(&mut srv_lines, Duration::from_secs(1)).await,
            format!(
                "NICK {}",
                eng.status_snapshot()["networks"][0]["nick"]
                    .as_str()
                    .unwrap()
            )
        );
        let nick = eng.status_snapshot()["networks"][0]["nick"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(
            read_line_with_timeout(&mut srv_lines, Duration::from_secs(1)).await,
            format!("USER {nick} 0 * :{nick}")
        );

        (eng, warns, cancel, io_task, srv_lines, srv_w)
    }

    #[tokio::test]
    async fn f013_nickserv_waits_for_vhost_before_joining_without_473_or_warnings() {
        let net_cfg = IrcNetworkConfig {
            name: "btn".into(),
            tracker_preset: Some("btn".into()),
            server: "127.0.0.1".into(),
            port: 6697,
            use_tls: false,
            nick: "testusr".into(),
            nickserv_password: Some(SecretString::new("ns_secret")),
            join_on_invite_only: false,
            channels: vec!["#BTN-Announce".into(), "#BTN".into()],
            announce_bot: Some("Barney".into()),
            ..Default::default()
        };
        let (eng, warns, cancel, io_task, mut srv_lines, mut srv_w) =
            spawn_duplex_irc_session(net_cfg).await;

        srv_w
            .write_all(b":killua-ng.irc.broadcasthe.net 001 testusr :Welcome\r\n")
            .await
            .unwrap();
        srv_w.flush().await.unwrap();
        assert_eq!(
            read_line_with_timeout(&mut srv_lines, Duration::from_secs(1)).await,
            "PRIVMSG NickServ :IDENTIFY ns_secret"
        );

        // NickServ confirms BEFORE vHost 396 arrives; client must wait >1s for vHost/services settle.
        srv_w
            .write_all(
                b":NickServ!services@irc.test NOTICE testusr :Password accepted - you are now recognized.\r\n",
            )
            .await
            .unwrap();
        srv_w.flush().await.unwrap();

        assert!(
            tokio::time::timeout(Duration::from_millis(1200), srv_lines.next_line())
                .await
                .is_err(),
            "JOIN must not fire at 1.2s before vHost (396) settles"
        );

        // At 1.2s, vHost 396 + services SAJOIN/INVITE complete; both channels join with 0 473s and 0 WARNs.
        srv_w
            .write_all(
                b":killua-ng.irc.broadcasthe.net 396 testusr testusr.member.example :is now your displayed host\r\n\
                  :testusr!u@testusr.member.example JOIN :#btn\r\n\
                  :BroBot!bot@irc.test INVITE testusr :#btn-announce\r\n",
            )
            .await
            .unwrap();
        srv_w.flush().await.unwrap();

        assert_eq!(
            read_line_with_timeout(&mut srv_lines, Duration::from_secs(1)).await,
            "JOIN #btn-announce"
        );
        srv_w
            .write_all(b":testusr!u@testusr.member.example JOIN :#btn-announce\r\n")
            .await
            .unwrap();
        srv_w.flush().await.unwrap();

        // Wait past the 1s post-396 pending_join_at deadline to confirm no redundant JOIN #BTN fires.
        assert!(
            tokio::time::timeout(Duration::from_millis(1200), srv_lines.next_line())
                .await
                .is_err(),
            "no redundant JOIN #BTN should be sent after SAJOIN"
        );

        let joined: Vec<String> =
            serde_json::from_value(eng.status_snapshot()["networks"][0]["joined_channels"].clone())
                .unwrap();
        assert!(joined.iter().any(|c| c.eq_ignore_ascii_case("#btn")));
        assert!(joined
            .iter()
            .any(|c| c.eq_ignore_ascii_case("#btn-announce")));
        assert!(
            warns.snapshot().is_empty(),
            "expected 0 warnings during NickServ/vHost sequence, got: {:?}",
            warns.snapshot()
        );

        cancel.cancel();
        let _ = io_task.await.unwrap();
    }

    #[tokio::test]
    async fn f013_transient_473_during_vhost_invite_settle_emits_zero_warnings_and_joins() {
        let net_cfg = IrcNetworkConfig {
            name: "btn".into(),
            tracker_preset: Some("btn".into()),
            server: "127.0.0.1".into(),
            port: 6697,
            use_tls: false,
            nick: "testusr".into(),
            join_on_invite_only: false,
            channels: vec!["#BTN-Announce".into(), "#BTN".into()],
            announce_bot: Some("Barney".into()),
            ..Default::default()
        };
        let (eng, warns, cancel, io_task, mut srv_lines, mut srv_w) =
            spawn_duplex_irc_session(net_cfg).await;

        // Server welcomes immediately; client sends JOIN before vHost/INVITE/SAJOIN settle.
        srv_w
            .write_all(b":killua-ng.irc.broadcasthe.net 001 testusr :Welcome\r\n")
            .await
            .unwrap();
        srv_w.flush().await.unwrap();

        assert_eq!(
            read_line_with_timeout(&mut srv_lines, Duration::from_secs(1)).await,
            "JOIN #BTN-Announce"
        );
        assert_eq!(
            read_line_with_timeout(&mut srv_lines, Duration::from_secs(1)).await,
            "JOIN #BTN"
        );

        // Reproduce exact NAS 473 responses before vHost/INVITE/SAJOIN completes 1s later.
        srv_w
            .write_all(
                b":killua-ng.irc.broadcasthe.net 473 testusr #btn-announce :Cannot join channel (invite only)\r\n\
                  :killua-ng.irc.broadcasthe.net 473 testusr #btn :Cannot join channel (invite only)\r\n",
            )
            .await
            .unwrap();
        srv_w.flush().await.unwrap();

        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(
            warns.snapshot().is_empty(),
            "transient 473 must not emit immediate WARN: {:?}",
            warns.snapshot()
        );

        // 1s later: vHost 396 applies, server SAJOINs #btn, and BroBot INVITEs #btn-announce.
        srv_w
            .write_all(
                b":killua-ng.irc.broadcasthe.net 396 testusr testusr.member.example :is now your displayed host\r\n\
                  :testusr!u@testusr.member.example JOIN :#btn\r\n\
                  :BroBot!bot@irc.test INVITE testusr :#btn-announce\r\n",
            )
            .await
            .unwrap();
        srv_w.flush().await.unwrap();

        // Clearing join_sent on 473 allows the subsequent INVITE to send JOIN #btn-announce.
        assert_eq!(
            read_line_with_timeout(&mut srv_lines, Duration::from_secs(1)).await,
            "JOIN #btn-announce"
        );
        srv_w
            .write_all(b":testusr!u@testusr.member.example JOIN :#btn-announce\r\n")
            .await
            .unwrap();
        srv_w.flush().await.unwrap();

        // Wait past the 6s warning grace window; deferred warnings were cancelled on JOIN.
        tokio::time::sleep(Duration::from_millis(5300)).await;

        let joined: Vec<String> =
            serde_json::from_value(eng.status_snapshot()["networks"][0]["joined_channels"].clone())
                .unwrap();
        assert!(joined.iter().any(|c| c.eq_ignore_ascii_case("#btn")));
        assert!(joined
            .iter()
            .any(|c| c.eq_ignore_ascii_case("#btn-announce")));
        assert!(
            warns.snapshot().is_empty(),
            "expected 0 warnings after transient 473 + vHost/INVITE join, got: {:?}",
            warns.snapshot()
        );

        cancel.cancel();
        let _ = io_task.await.unwrap();
    }

    #[tokio::test]
    async fn f013_473_retries_after_396_vhost_and_warns_only_when_persistently_unjoined() {
        let net_cfg = IrcNetworkConfig {
            name: "btn".into(),
            tracker_preset: Some("btn".into()),
            server: "127.0.0.1".into(),
            port: 6697,
            use_tls: false,
            nick: "testusr".into(),
            join_on_invite_only: false,
            channels: vec!["#BTN-Announce".into(), "#locked".into()],
            ..Default::default()
        };
        let (_eng, warns, cancel, io_task, mut srv_lines, mut srv_w) =
            spawn_duplex_irc_session(net_cfg).await;

        srv_w
            .write_all(b":irc.test 001 testusr :Welcome\r\n")
            .await
            .unwrap();
        srv_w.flush().await.unwrap();

        assert_eq!(
            read_line_with_timeout(&mut srv_lines, Duration::from_secs(1)).await,
            "JOIN #BTN-Announce"
        );
        assert_eq!(
            read_line_with_timeout(&mut srv_lines, Duration::from_secs(1)).await,
            "JOIN #locked"
        );

        srv_w
            .write_all(
                b":irc.test 473 testusr #btn-announce :Cannot join channel (invite only)\r\n\
                  :irc.test 473 testusr #locked :Cannot join channel (invite only)\r\n",
            )
            .await
            .unwrap();
        srv_w.flush().await.unwrap();

        // vHost 396 arrives without INVITE/SAJOIN: client retries JOIN once after 1s settle.
        srv_w
            .write_all(
                b":irc.test 396 testusr testusr.member.example :is now your displayed host\r\n",
            )
            .await
            .unwrap();
        srv_w.flush().await.unwrap();

        assert_eq!(
            read_line_with_timeout(&mut srv_lines, Duration::from_secs(2)).await,
            "JOIN #BTN-Announce"
        );
        assert_eq!(
            read_line_with_timeout(&mut srv_lines, Duration::from_secs(2)).await,
            "JOIN #locked"
        );

        // #btn-announce now succeeds under vHost, while #locked remains persistently 473.
        srv_w
            .write_all(
                b":testusr!u@testusr.member.example JOIN :#btn-announce\r\n\
                  :irc.test 473 testusr #locked :Cannot join channel (invite only)\r\n",
            )
            .await
            .unwrap();
        srv_w.flush().await.unwrap();

        // Wait until the 6s grace deadline expires and verify #locked logs exactly 1 WARN.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(7);
        while warns.snapshot().is_empty() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        let captured = warns.snapshot();
        assert_eq!(
            captured.len(),
            1,
            "expected exactly 1 WARN for persistently unjoined #locked, got: {captured:?}"
        );
        assert!(captured[0].contains("473") && captured[0].contains("#locked"));

        cancel.cancel();
        let _ = io_task.await.unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn explicit_action_fast_failure_persists_after_announce_durability() {
        let db = Arc::new(Database::open_in_memory().unwrap());
        let store = Arc::new(RacerStore::new(Arc::clone(&db)));
        let filter_cfg = AutobrrFilterConfig {
            id: Some("f-fast-fail".into()),
            name: "Fast-Fail".into(),
            enabled: true,
            trackers: vec!["ptp".into()],
            dedup_window_hours: Some(12),
            ..Default::default()
        };
        store
            .upsert_filter(&monarr_db::RacerFilterRow {
                id: "f-fast-fail".into(),
                name: "Fast-Fail".into(),
                enabled: true,
                priority: 0,
                filter_json: serde_json::to_value(&filter_cfg).unwrap(),
                updated_at: Utc::now(),
            })
            .await
            .unwrap();

        let action = RacerActionRow {
            id: "act-fast-fail".into(),
            filter_id: "f-fast-fail".into(),
            name: "Unconfigured Webhook".into(),
            action_type: "webhook".into(),
            enabled: true,
            priority: 0,
            continue_on_error: false,
            delay_secs: 0,
            max_grabs_per_hour: None,
            retry_max: 0,
            retry_backoff_secs: 1,
            config_json: json!({}),
            updated_at: Utc::now(),
        };

        let events = EventBus::default();
        let mut rx = events.subscribe();
        let eng = RacerEngine::new(
            RacerConfig {
                listen_only: false,
                ..Default::default()
            },
            events.clone(),
        );
        eng.attach_store(Arc::clone(&store));
        eng.set_autobrr_filters(vec![filter_cfg]).unwrap();
        eng.set_filter_actions(HashMap::from([("f-fast-fail".into(), vec![action])]));

        let cancel = CancellationToken::new();
        let (pipe, worker) = ActionPipeline::spawn_supervised(
            ActionExecutionDeps {
                store: Some(Arc::clone(&store)),
                events,
                ..Default::default()
            },
            cancel.child_token(),
        );
        eng.attach_action_pipeline(pipe);

        let ann = IrcAnnounce {
            tracker: "ptp".into(),
            title: "Fast.Failure.2025.1080p.BluRay".into(),
            download_url: "irc://ptp/torrent/42".into(),
            size_bytes: 1_000_000,
            is_freeleech: true,
            metadata: None,
        };
        assert!(eng.process_announce(ann.clone()).is_some());

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        let persisted = loop {
            let rows = store
                .query_announces(&RacerAnnounceQuery::default())
                .await
                .unwrap();
            if let Some(row) = rows
                .into_iter()
                .find(|r| r.action_summary.iter().any(|s| s.status == "failed"))
            {
                break row;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for fast failed action summary to persist"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        assert_eq!(persisted.decision, "matched");
        assert_eq!(persisted.action_summary.len(), 1);
        assert_eq!(persisted.action_summary[0].action_id, "act-fast-fail");
        assert_eq!(persisted.action_summary[0].status, "failed");

        let ev = tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            ev,
            MonarrEvent::RacerActionExecuted { ref status, .. } if status == "failed"
        ));

        // Verify restore treats pending matched rows as a conservative dedup hold while failed rows are not.
        store
            .insert_announce_and_prune(
                &RacerAnnounceRow {
                    id: "ann-pending-hold".into(),
                    network_id: Some("ptp".into()),
                    tracker_key: "ptp".into(),
                    channel: "#announce".into(),
                    sender: "bot".into(),
                    title: "Pending.Hold.2025.1080p.BluRay".into(),
                    category: None,
                    size_bytes: 1_000_000,
                    is_freeleech: true,
                    is_fasttorrent: false,
                    uploader: None,
                    info_hash: None,
                    download_locator: "irc://ptp/torrent/43".into(),
                    matched_filter_id: Some("f-fast-fail".into()),
                    matched_filter_name: Some("Fast-Fail".into()),
                    decision: "matched".into(),
                    rejection_reason: None,
                    action_summary: vec![ActionExecutionSummary {
                        action_id: "act-fast-fail".into(),
                        action_type: "webhook".into(),
                        status: "pending".into(),
                        latency_ms: 0,
                        detail: None,
                    }],
                    created_at: Utc::now(),
                },
                MAX_RACER_ANNOUNCES_ROWS,
            )
            .await
            .unwrap();

        let rebooted = RacerEngine::new(
            RacerConfig {
                listen_only: false,
                ..Default::default()
            },
            EventBus::default(),
        );
        rebooted.attach_store(Arc::clone(&store));
        rebooted.reload_from_store().await.unwrap();
        assert!(rebooted.process_announce(ann).is_some());
        assert!(rebooted
            .process_announce(IrcAnnounce {
                tracker: "ptp".into(),
                title: "Pending.Hold.2025.1080p.BluRay".into(),
                download_url: "irc://ptp/torrent/43".into(),
                size_bytes: 1_000_000,
                is_freeleech: true,
                metadata: None,
            })
            .is_none());

        cancel.cancel();
        let _ = worker.await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn explicit_action_not_dispatched_when_announce_insert_fails() {
        let db = Arc::new(Database::open_in_memory().unwrap());
        db.with_conn(|conn| {
            conn.execute_batch(
                "CREATE TRIGGER fail_racer_announce_insert
                 BEFORE INSERT ON racer_announces
                 BEGIN
                     SELECT RAISE(ABORT, 'simulated insert failure');
                 END;",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();
        let store = Arc::new(RacerStore::new(Arc::clone(&db)));

        let filter_cfg = AutobrrFilterConfig {
            id: Some("f-insert-fail".into()),
            name: "Insert-Fail".into(),
            enabled: true,
            trackers: vec!["ptp".into()],
            ..Default::default()
        };
        let action = RacerActionRow {
            id: "act-catalog".into(),
            filter_id: "f-insert-fail".into(),
            name: "Catalog".into(),
            action_type: "internal_catalog".into(),
            enabled: true,
            priority: 0,
            continue_on_error: false,
            delay_secs: 0,
            max_grabs_per_hour: None,
            retry_max: 0,
            retry_backoff_secs: 1,
            config_json: json!({}),
            updated_at: Utc::now(),
        };

        let events = EventBus::default();
        let mut rx = events.subscribe();
        let eng = RacerEngine::new(
            RacerConfig {
                listen_only: false,
                ..Default::default()
            },
            events.clone(),
        );
        eng.attach_store(Arc::clone(&store));
        eng.set_autobrr_filters(vec![filter_cfg]).unwrap();
        eng.set_filter_actions(HashMap::from([("f-insert-fail".into(), vec![action])]));

        let cancel = CancellationToken::new();
        let (pipe, worker) = ActionPipeline::spawn_supervised(
            ActionExecutionDeps {
                store: Some(Arc::clone(&store)),
                events,
                ..Default::default()
            },
            cancel.child_token(),
        );
        eng.attach_action_pipeline(pipe.clone());

        let ann = IrcAnnounce {
            tracker: "ptp".into(),
            title: "Trigger.Blocked.2025.1080p.BluRay".into(),
            download_url: "irc://ptp/torrent/99".into(),
            size_bytes: 1_000_000,
            is_freeleech: true,
            metadata: None,
        };
        assert!(eng.process_announce(ann).is_some());

        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            matches!(
                rx.try_recv(),
                Err(tokio::sync::broadcast::error::TryRecvError::Empty)
            ),
            "insert failure must prevent any action or event dispatch"
        );
        assert!(store
            .query_announces(&RacerAnnounceQuery::default())
            .await
            .unwrap()
            .is_empty());

        let reserved = (0..ACTION_QUEUE_CAP)
            .map(|_| pipe.try_reserve())
            .collect::<Result<Vec<_>>>();
        assert!(
            reserved.is_ok(),
            "failed persistence must drop the owned permit without leaking queue capacity"
        );
        drop(reserved);

        cancel.cancel();
        let _ = worker.await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn implicit_catalog_not_dispatched_when_announce_insert_fails() {
        let db = Arc::new(Database::open_in_memory().unwrap());
        db.with_conn(|conn| {
            conn.execute_batch(
                "CREATE TRIGGER fail_racer_announce_insert
                 BEFORE INSERT ON racer_announces
                 BEGIN
                     SELECT RAISE(ABORT, 'simulated insert failure');
                 END;",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();
        let store = Arc::new(RacerStore::new(Arc::clone(&db)));

        let filter_cfg = AutobrrFilterConfig {
            id: Some("f-implicit-insert-fail".into()),
            name: "Implicit-Insert-Fail".into(),
            enabled: true,
            trackers: vec!["ptp".into()],
            ..Default::default()
        };

        let events = EventBus::default();
        let mut rx = events.subscribe();
        let eng = RacerEngine::new(
            RacerConfig {
                listen_only: false,
                ..Default::default()
            },
            events,
        );
        eng.attach_store(Arc::clone(&store));
        eng.set_autobrr_filters(vec![filter_cfg]).unwrap();

        let ann = IrcAnnounce {
            tracker: "ptp".into(),
            title: "Implicit.Blocked.2025.1080p.BluRay".into(),
            download_url: "irc://ptp/torrent/101".into(),
            size_bytes: 1_000_000,
            is_freeleech: true,
            metadata: None,
        };
        assert!(eng.process_announce(ann.clone()).is_some());

        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            matches!(
                rx.try_recv(),
                Err(tokio::sync::broadcast::error::TryRecvError::Empty)
            ),
            "insert failure must prevent implicit ReleaseAnnounced dispatch"
        );

        // No-filters implicit racer:catalog path must also fail closed on insert failure.
        eng.set_autobrr_filters(vec![]).unwrap();
        assert!(eng.process_announce(ann).is_some());

        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            matches!(
                rx.try_recv(),
                Err(tokio::sync::broadcast::error::TryRecvError::Empty)
            ),
            "insert failure must prevent no-filter implicit racer:catalog dispatch"
        );
        assert!(store
            .query_announces(&RacerAnnounceQuery::default())
            .await
            .unwrap()
            .is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn implicit_catalog_publishes_event_only_after_announce_row_is_durable() {
        let db = Arc::new(Database::open_in_memory().unwrap());
        let store = Arc::new(RacerStore::new(Arc::clone(&db)));

        let filter_cfg = AutobrrFilterConfig {
            id: Some("f-implicit-ok".into()),
            name: "Implicit-Ok".into(),
            enabled: true,
            trackers: vec!["ptp".into()],
            ..Default::default()
        };

        let events = EventBus::default();
        let mut rx = events.subscribe();
        let eng = RacerEngine::new(
            RacerConfig {
                listen_only: false,
                ..Default::default()
            },
            events,
        );
        eng.attach_store(Arc::clone(&store));
        eng.set_autobrr_filters(vec![filter_cfg]).unwrap();

        let ann = IrcAnnounce {
            tracker: "ptp".into(),
            title: "Implicit.Durable.2025.1080p.BluRay".into(),
            download_url: "irc://ptp/torrent/102".into(),
            size_bytes: 1_000_000,
            is_freeleech: true,
            metadata: None,
        };
        assert!(eng.process_announce(ann).is_some());

        let ev = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        let ann_id = match ev {
            MonarrEvent::ReleaseAnnounced {
                announce_id: Some(id),
                ..
            } => id,
            other => panic!("expected ReleaseAnnounced with announce_id, got {other:?}"),
        };

        let rows = store
            .query_announces(&RacerAnnounceQuery::default())
            .await
            .unwrap();
        let row = rows
            .iter()
            .find(|r| r.id == ann_id)
            .expect("matched announce row must already be durable at event consumption");
        assert_eq!(row.decision, "matched");

        // No-filters implicit racer:catalog path must also persist row before publishing event.
        eng.set_autobrr_filters(vec![]).unwrap();
        let no_filter_ann = IrcAnnounce {
            tracker: "ptp".into(),
            title: "Implicit.NoFilter.Durable.2025.1080p.BluRay".into(),
            download_url: "irc://ptp/torrent/1020".into(),
            size_bytes: 1_000_000,
            is_freeleech: true,
            metadata: None,
        };
        assert!(eng.process_announce(no_filter_ann).is_some());

        let ev2 = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        let ann_id2 = match ev2 {
            MonarrEvent::ReleaseAnnounced {
                ref source,
                announce_id: Some(ref id),
                ..
            } => {
                assert_eq!(source, "racer:catalog");
                id.clone()
            }
            other => {
                panic!("expected racer:catalog ReleaseAnnounced with announce_id, got {other:?}")
            }
        };

        let rows2 = store
            .query_announces(&RacerAnnounceQuery::default())
            .await
            .unwrap();
        let row2 = rows2
            .iter()
            .find(|r| r.id == ann_id2)
            .expect("no-filter catalog announce row must already be durable at event consumption");
        assert_eq!(row2.decision, "matched");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn async_dispatch_honors_kill_switch_and_listen_only_before_publish_and_slot_send() {
        async fn wait_for_rejected_row(store: &RacerStore, title: &str) -> RacerAnnounceRow {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            loop {
                let rows = store
                    .query_announces(&RacerAnnounceQuery::default())
                    .await
                    .unwrap();
                if let Some(row) = rows.into_iter().find(|r| {
                    r.title == title
                        && !r.action_summary.is_empty()
                        && r.action_summary.iter().all(|s| s.status == "rejected")
                }) {
                    return row;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "timed out waiting for stored rejected state for '{title}'"
                );
                tokio::task::yield_now().await;
            }
        }

        let db = Arc::new(Database::open_in_memory().unwrap());
        let store = Arc::new(RacerStore::new(Arc::clone(&db)));

        let events = EventBus::default();
        let mut rx = events.subscribe();
        let eng = RacerEngine::new(
            RacerConfig {
                listen_only: false,
                ..Default::default()
            },
            events.clone(),
        );
        eng.attach_store(Arc::clone(&store));

        // 1) No-filters implicit catalog suppressed if listen-only is enabled before async publish.
        let ann1 = IrcAnnounce {
            tracker: "ptp".into(),
            title: "Hold.Before.Publish.1080p".into(),
            download_url: "irc://ptp/torrent/201".into(),
            size_bytes: 1_000_000,
            is_freeleech: true,
            metadata: None,
        };
        assert!(eng.process_announce(ann1.clone()).is_some());
        eng.set_listen_only(true);
        let row1 = wait_for_rejected_row(&store, &ann1.title).await;
        assert_eq!(row1.decision, "matched");
        assert_eq!(row1.action_summary.len(), 1);
        assert_eq!(row1.action_summary[0].action_type, "internal_catalog");
        assert_eq!(row1.action_summary[0].status, "rejected");
        assert!(row1.action_summary[0]
            .detail
            .as_deref()
            .is_some_and(|d| d.contains("listen-only")));
        assert!(matches!(
            rx.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty)
        ));

        // 2) Explicit action slot.send suppressed if listen-only is enabled while waiting for insert.
        eng.set_listen_only(false);
        let filter_cfg = AutobrrFilterConfig {
            id: Some("f-hold-slot".into()),
            name: "Hold-Slot".into(),
            enabled: true,
            trackers: vec!["ptp".into()],
            dedup_window_hours: Some(12),
            ..Default::default()
        };
        let action = RacerActionRow {
            id: "act-hold-slot".into(),
            filter_id: "f-hold-slot".into(),
            name: "Webhook".into(),
            action_type: "webhook".into(),
            enabled: true,
            priority: 0,
            continue_on_error: false,
            delay_secs: 0,
            max_grabs_per_hour: None,
            retry_max: 0,
            retry_backoff_secs: 1,
            config_json: json!({}),
            updated_at: Utc::now(),
        };
        eng.set_autobrr_filters(vec![filter_cfg.clone()]).unwrap();
        eng.set_filter_actions(HashMap::from([("f-hold-slot".into(), vec![action])]));

        let cancel = CancellationToken::new();
        let (pipe, worker) = ActionPipeline::spawn_supervised(
            ActionExecutionDeps {
                store: Some(Arc::clone(&store)),
                events,
                ..Default::default()
            },
            cancel.child_token(),
        );
        eng.attach_action_pipeline(pipe.clone());

        let ann2 = IrcAnnounce {
            tracker: "ptp".into(),
            title: "Hold.Before.Slot.Send.1080p".into(),
            download_url: "irc://ptp/torrent/202".into(),
            size_bytes: 1_000_000,
            is_freeleech: true,
            metadata: None,
        };
        assert!(eng.process_announce(ann2.clone()).is_some());
        eng.set_listen_only(true);
        let row2 = wait_for_rejected_row(&store, &ann2.title).await;
        assert_eq!(row2.decision, "matched");
        assert_eq!(row2.action_summary.len(), 1);
        assert_eq!(row2.action_summary[0].action_id, "act-hold-slot");
        assert_eq!(row2.action_summary[0].status, "rejected");
        assert!(row2.action_summary[0]
            .detail
            .as_deref()
            .is_some_and(|d| d.contains("listen-only")));
        assert!(matches!(
            rx.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty)
        ));
        let reserved = (0..ACTION_QUEUE_CAP)
            .map(|_| pipe.try_reserve())
            .collect::<Result<Vec<_>>>();
        assert!(
            reserved.is_ok(),
            "suppressed slot.send must drop owned permit without leaking queue capacity"
        );
        drop(reserved);

        // 3) Filtered implicit catalog suppressed if kill switch trips before async publish.
        eng.set_listen_only(false);
        eng.set_filter_actions(HashMap::new());
        let ann3 = IrcAnnounce {
            tracker: "ptp".into(),
            title: "KillSwitch.Before.Publish.1080p".into(),
            download_url: "irc://ptp/torrent/203".into(),
            size_bytes: 1_000_000,
            is_freeleech: true,
            metadata: None,
        };
        assert!(eng.process_announce(ann3.clone()).is_some());
        eng.trigger_emergency_disconnect("ptp", "test kill switch SENSITIVE_TRACKER_MARKER");
        let row3 = wait_for_rejected_row(&store, &ann3.title).await;
        assert_eq!(row3.decision, "matched");
        assert_eq!(row3.action_summary.len(), 1);
        assert_eq!(row3.action_summary[0].action_type, "internal_catalog");
        assert_eq!(row3.action_summary[0].status, "rejected");
        assert!(row3.action_summary[0]
            .detail
            .as_deref()
            .is_some_and(|d| d.contains("kill-switch") && !d.contains("SENSITIVE_TRACKER_MARKER")));
        assert!(!row3
            .rejection_reason
            .as_deref()
            .unwrap_or("")
            .contains("SENSITIVE_TRACKER_MARKER"));
        assert!(matches!(
            rx.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty)
        ));

        // Definitively canceled rows must not suppress future announces after fresh dedup restore.
        store
            .upsert_filter(&monarr_db::RacerFilterRow {
                id: "f-hold-slot".into(),
                name: "Hold-Slot".into(),
                enabled: true,
                priority: 0,
                filter_json: serde_json::to_value(&filter_cfg).unwrap(),
                updated_at: Utc::now(),
            })
            .await
            .unwrap();
        let rebooted = RacerEngine::new(
            RacerConfig {
                listen_only: false,
                ..Default::default()
            },
            EventBus::default(),
        );
        rebooted.attach_store(Arc::clone(&store));
        rebooted.reload_from_store().await.unwrap();
        assert!(
            rebooted.process_announce(ann1).is_some(),
            "canceled implicit no-filter row must not suppress on fresh dedup restore"
        );
        assert!(
            rebooted.process_announce(ann2).is_some(),
            "canceled explicit action row must not suppress on fresh dedup restore"
        );
        assert!(
            rebooted.process_announce(ann3).is_some(),
            "canceled implicit filtered row must not suppress on fresh dedup restore"
        );

        cancel.cancel();
        let _ = worker.await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn explicit_actions_without_pipeline_fail_closed_before_dedup_and_rate_limit() {
        let db = Arc::new(Database::open_in_memory().unwrap());
        let store = Arc::new(RacerStore::new(Arc::clone(&db)));

        let filter_cfg = AutobrrFilterConfig {
            id: Some("f-no-pipe".into()),
            name: "No-Pipe".into(),
            enabled: true,
            trackers: vec!["ptp".into()],
            dedup_window_hours: Some(12),
            max_downloads_per_hour: Some(1),
            ..Default::default()
        };
        let action = RacerActionRow {
            id: "act-no-pipe".into(),
            filter_id: "f-no-pipe".into(),
            name: "Webhook".into(),
            action_type: "webhook".into(),
            enabled: true,
            priority: 0,
            continue_on_error: false,
            delay_secs: 0,
            max_grabs_per_hour: None,
            retry_max: 0,
            retry_backoff_secs: 1,
            config_json: json!({}),
            updated_at: Utc::now(),
        };

        let events = EventBus::default();
        let mut rx = events.subscribe();
        let eng = RacerEngine::new(
            RacerConfig {
                listen_only: false,
                ..Default::default()
            },
            events.clone(),
        );
        eng.attach_store(Arc::clone(&store));
        eng.set_autobrr_filters(vec![filter_cfg]).unwrap();
        eng.set_filter_actions(HashMap::from([("f-no-pipe".into(), vec![action])]));

        let ann = IrcAnnounce {
            tracker: "ptp".into(),
            title: "No.Pipeline.2025.1080p.BluRay".into(),
            download_url: "irc://ptp/torrent/103".into(),
            size_bytes: 1_000_000,
            is_freeleech: true,
            metadata: None,
        };
        assert!(eng.process_announce(ann.clone()).is_none());

        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            matches!(
                rx.try_recv(),
                Err(tokio::sync::broadcast::error::TryRecvError::Empty)
            ),
            "missing ActionPipeline must fail closed without falling back to implicit dispatch"
        );

        let cancel = CancellationToken::new();
        let (pipe, worker) = ActionPipeline::spawn_supervised(
            ActionExecutionDeps {
                store: Some(Arc::clone(&store)),
                events,
                ..Default::default()
            },
            cancel.child_token(),
        );
        eng.attach_action_pipeline(pipe);

        assert!(
            eng.process_announce(ann).is_some(),
            "fail-closed rejection must not consume dedup or rate-limit budget"
        );

        cancel.cancel();
        let _ = worker.await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn auto016_send_irc_reply_blocks_commas_cableguy_and_irckey() {
        let eng = RacerEngine::new(RacerConfig::default(), EventBus::default());
        let proof = EmailBridgeReplyProof {
            email_uid: 1,
            thread_id: "thr-1".into(),
            sender_email: "op@example.test".into(),
        };
        for bad_target in [
            "#safe,#BTN-Announce",
            "#safe,#BTN-Support",
            "CableGuy",
            "a b",
        ] {
            assert!(
                eng.send_irc_reply("btn", bad_target, vec!["hi".into()], &[], proof.clone())
                    .is_err(),
                "expected send_irc_reply to reject target '{bad_target}'"
            );
        }
        assert!(eng
            .send_irc_reply(
                "btn",
                "someone",
                vec!["ENTER #chan u IRCKey=SECRET".into()],
                &[],
                proof
            )
            .is_err());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn auto021_kill_switch_before_admission_does_not_burn_rate_or_dedup() {
        let events = EventBus::default();
        let eng = RacerEngine::new(
            RacerConfig {
                listen_only: false,
                ..Default::default()
            },
            events,
        );
        eng.set_autobrr_filters(vec![AutobrrFilterConfig {
            id: Some("f-ks-rl".into()),
            name: "KS-RL".into(),
            enabled: true,
            trackers: vec!["ptp".into()],
            dedup_window_hours: Some(12),
            max_downloads_per_hour: Some(1),
            ..Default::default()
        }])
        .unwrap();

        let ann = IrcAnnounce {
            tracker: "ptp".into(),
            title: "KillSwitch.Test.2025.1080p.BluRay".into(),
            download_url: "irc://ptp/torrent/909".into(),
            size_bytes: 1_000_000,
            is_freeleech: true,
            metadata: None,
        };
        eng.trigger_emergency_disconnect("ptp", "test kill-switch");
        assert!(eng.process_announce(ann.clone()).is_none());

        eng.clear_network_kill_switch_flag("ptp");
        assert!(eng.is_kill_switched());
        eng.kill_switched.store(false, Ordering::SeqCst);
        assert!(eng.process_announce(ann).is_some());
    }

    #[test]
    fn db_supervised_network_registers_updates_and_unregisters_telemetry() {
        let eng = RacerEngine::new(
            RacerConfig {
                irc_networks: vec![],
                ..Default::default()
            },
            EventBus::default(),
        );
        let spec = SupervisedNetworkSpec {
            network_id: "net-btn-1".into(),
            config: monarr_core::config::IrcNetworkConfig {
                name: "btn".into(),
                server: "irc.broadcasthe.net".into(),
                port: 6697,
                nick: "tester".into(),
                tracker_preset: Some("btn".into()),
                channels: vec!["#btn-announce".into()],
                ..Default::default()
            },
            definition_id: "btn".into(),
            enabled: true,
            sasl_mechanism: SaslMechanism::None,
            server_password: None,
            announce_bots: vec![],
            allow_private_or_plaintext: false,
        };

        assert_eq!(
            eng.status_snapshot()["networks"].as_array().unwrap().len(),
            0
        );
        IrcHost::register_network(&eng, &spec);
        IrcHost::set_connected(&eng, "btn", true, None);
        IrcHost::set_channel_joined(&eng, "btn", "#btn-announce", true);
        eng.record_observation(
            "btn",
            &IrcAnnounce {
                tracker: "btn".into(),
                title: "Telemetry.Check.S01E01.1080p.WEB-DL".into(),
                download_url: "irc://btn/torrent/42".into(),
                size_bytes: 512_000_000,
                is_freeleech: true,
                metadata: None,
            },
        );
        // Re-registering metadata preserves live counters and joined channels.
        IrcHost::register_network(&eng, &spec);

        let snap = eng.status_snapshot();
        let nets = snap["networks"].as_array().unwrap();
        assert_eq!(nets.len(), 1);
        assert_eq!(nets[0]["name"], "btn");
        assert_eq!(nets[0]["network_id"], "net-btn-1");
        assert_eq!(nets[0]["connected"], true);
        assert_eq!(nets[0]["joined_channels"], json!(["#btn-announce"]));
        assert_eq!(nets[0]["announces_seen"], 1);
        assert!(nets[0]["last_announce_at"].is_string());

        IrcHost::unregister_network(&eng, "BTN");
        assert_eq!(
            eng.status_snapshot()["networks"].as_array().unwrap().len(),
            0
        );
    }
}
