use crate::arr::NotificationSeverity;
use crate::qbit::{QbitServerState, QbitSyncStateKind, QbitVpnHealth};
use crate::types::{MediaKind, ModuleId, ModuleState, TransferBackendKind, TransferInfo};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use tokio::sync::broadcast;

/// ISA-18.2 notification priority tier for Mycelium swarm alerts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SwarmAlertTier {
    Urgent,
    Tactical,
    Digest,
}

impl SwarmAlertTier {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Urgent => "urgent",
            Self::Tactical => "tactical",
            Self::Digest => "digest",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[allow(clippy::large_enum_variant)]
pub enum MonarrEvent {
    ModuleStateChanged {
        module: ModuleId,
        state: ModuleState,
        detail: Option<String>,
        at: DateTime<Utc>,
    },
    ReleaseAnnounced {
        source: String,
        tracker: String,
        title: String,
        download_url: String,
        size_bytes: u64,
        is_freeleech: bool,
        #[serde(default)]
        announce_id: Option<String>,
        #[serde(default)]
        filter_id: Option<String>,
        #[serde(default)]
        target_catalog: Option<String>,
        #[serde(default)]
        category_override: Option<String>,
        at: DateTime<Utc>,
    },
    TransferAdded {
        info_hash: String,
        name: String,
        backend: TransferBackendKind,
        at: DateTime<Utc>,
    },
    TransferAttemptReady {
        attempt: crate::TransferAttemptRef,
        at: DateTime<Utc>,
    },
    TransferCompleted {
        info_hash: String,
        name: String,
        backend: TransferBackendKind,
        save_path: PathBuf,
        at: DateTime<Utc>,
    },
    FileImported {
        catalog_item_id: String,
        kind: MediaKind,
        source_path: PathBuf,
        dest_path: PathBuf,
        hardlinked: bool,
        #[serde(default)]
        media_file_id: Option<String>,
        #[serde(default)]
        is_upgrade: bool,
        #[serde(default)]
        quality_label: Option<String>,
        #[serde(default)]
        release_group: Option<String>,
        #[serde(default)]
        custom_format_score: Option<i32>,
        #[serde(default)]
        season: Option<i32>,
        #[serde(default)]
        episode: Option<i32>,
        at: DateTime<Utc>,
    },
    CrossSeedMatched {
        source_info_hash: String,
        candidate_info_hash: String,
        tracker: String,
        injected: bool,
        at: DateTime<Utc>,
    },
    GuardianAction {
        info_hash: String,
        action: String,
        dry_run: bool,
        reason: String,
        at: DateTime<Utc>,
    },
    IndexerHealthChanged {
        indexer_id: String,
        healthy: bool,
        reason: Option<String>,
        at: DateTime<Utc>,
    },
    TransferBound {
        info_hash: String,
        catalog_item_id: String,
        indexer_id: Option<String>,
        state: String,
        at: DateTime<Utc>,
    },
    ReleaseBlocklisted {
        info_hash: String,
        catalog_item_id: Option<String>,
        release_title: String,
        reason: String,
        at: DateTime<Utc>,
    },
    PostProcessCompleted {
        module: ModuleId,
        catalog_item_id: String,
        media_file_id: String,
        dry_run: bool,
        summary: String,
        at: DateTime<Utc>,
    },
    MediaRequested {
        request_id: String,
        kind: MediaKind,
        title: String,
        requested_by: String,
        at: DateTime<Utc>,
    },
    RetentionEvaluated {
        catalog_item_id: String,
        dry_run: bool,
        blocked_by_safety: bool,
        reason: String,
        at: DateTime<Utc>,
    },
    WatchEventRecorded {
        catalog_item_id: String,
        media_file_id: String,
        profile_name: String,
        completed: bool,
        at: DateTime<Utc>,
    },
    PlexSessionUpdated {
        active_count: usize,
        transcode_count: usize,
        sessions_summary: Vec<String>,
        at: DateTime<Utc>,
    },
    PlexScanTriggered {
        section_key: String,
        path: Option<String>,
        batched_files: usize,
        dry_run: bool,
        at: DateTime<Utc>,
    },
    MetadataBackfillUpdated {
        processed: usize,
        updated: usize,
        remaining: usize,
        failed: usize,
        at: DateTime<Utc>,
    },
    PolicyBundleSynced {
        bundle_id: String,
        dry_run: bool,
        changes: usize,
        at: DateTime<Utc>,
    },
    NotificationDispatched {
        channel: String,
        event_kind: String,
        dry_run: bool,
        #[serde(default)]
        tier: Option<SwarmAlertTier>,
        #[serde(default)]
        severity: Option<NotificationSeverity>,
        at: DateTime<Utc>,
    },
    SwarmAlert {
        tier: SwarmAlertTier,
        severity: NotificationSeverity,
        category: String,
        title: String,
        message: String,
        #[serde(default)]
        info_hash: Option<String>,
        #[serde(default)]
        dedup_key: Option<String>,
        at: DateTime<Utc>,
    },
    IrcMentioned {
        network: String,
        channel: String,
        sender: String,
        is_direct_message: bool,
        message: String,
        #[serde(default)]
        context_lines: Vec<String>,
        at: DateTime<Utc>,
    },
    SiteErrorCaptured {
        fingerprint: String,
        severity: String,
        source: String,
        message: String,
        route_or_tab: String,
        count: u64,
        at: DateTime<Utc>,
    },
    AutoRemediationUpdated {
        fingerprint: String,
        stage: String,
        summary: String,
        plan_excerpt: Option<String>,
        branch: Option<String>,
        pr_url: Option<String>,
        at: DateTime<Utc>,
    },
    CatalogItemAdded {
        catalog_item_id: String,
        kind: MediaKind,
        title: String,
        external_id: Option<String>,
        at: DateTime<Utc>,
    },
    CatalogItemDeleted {
        catalog_item_id: String,
        kind: MediaKind,
        title: String,
        deleted_files: usize,
        added_exclusion: bool,
        at: DateTime<Utc>,
    },
    MediaFileDeleted {
        catalog_item_id: String,
        media_file_id: String,
        old_path: String,
        replaced_by_upgrade: bool,
        at: DateTime<Utc>,
    },
    FileRenamed {
        catalog_item_id: String,
        media_file_id: String,
        old_path: String,
        new_path: String,
        at: DateTime<Utc>,
    },
    MediaProbed {
        catalog_item_id: String,
        media_file_id: String,
        kind: MediaKind,
        at: DateTime<Utc>,
    },
    TransferFailed {
        info_hash: String,
        catalog_item_id: Option<String>,
        #[serde(default)]
        node_ids: Vec<String>,
        kind: Option<MediaKind>,
        release_title: String,
        category: Option<String>,
        verdict: String,
        reason: String,
        should_blocklist: bool,
        already_blocklisted: bool,
        auto_retry: bool,
        at: DateTime<Utc>,
    },
    TransferShareLimitReached {
        info_hash: String,
        name: String,
        backend: TransferBackendKind,
        reason: String,
        ratio: f64,
        seed_time_secs: u64,
        inactive_secs: u64,
        at: DateTime<Utc>,
    },
    IndexerRssPolled {
        indexer_id: String,
        new_items: usize,
    },
    RacerActionExecuted {
        announce_id: String,
        filter_id: String,
        filter_name: String,
        action_type: String,
        tracker: String,
        title: String,
        status: String,
        detail: Option<String>,
        at: DateTime<Utc>,
    },
    IrcConnectionChanged {
        network_id: String,
        network_name: String,
        connected: bool,
        reason: Option<String>,
        at: DateTime<Utc>,
    },
    MediaRequestUpdated {
        request_id: String,
        kind: MediaKind,
        title: String,
        status: String,
        requested_by: String,
        actor: Option<String>,
        reason: Option<String>,
        at: DateTime<Utc>,
    },
    MediaIssueReported {
        issue_id: String,
        kind: MediaKind,
        title: String,
        issue_type: String,
        reported_by: String,
        message: String,
        at: DateTime<Utc>,
    },
    MediaIssueResolved {
        issue_id: String,
        kind: MediaKind,
        title: String,
        resolved_by: String,
        resolution_note: Option<String>,
        at: DateTime<Utc>,
    },
    PlexLibrarySynced {
        sections_synced: usize,
        items_synced: usize,
        matched_count: usize,
        at: DateTime<Utc>,
    },
    FeedDownloadProgress {
        source_kind: String,
        item_id: String,
        channel_id: Option<String>,
        title: String,
        stage: String,
        percent: Option<f32>,
        downloaded_bytes: u64,
        total_bytes: Option<u64>,
        speed_bps: Option<u64>,
        eta_secs: Option<u64>,
        at: DateTime<Utc>,
    },
    GuardianAutomationCompleted {
        tags_added: usize,
        tags_removed: usize,
        categories_updated: usize,
        share_limits_updated: usize,
        dry_run: bool,
        at: DateTime<Utc>,
    },
    LiveTvStreamFailover {
        channel_id: String,
        channel_name: String,
        from_stream_id: String,
        to_stream_id: String,
        reason: String,
        at: DateTime<Utc>,
    },
    LiveTvChannelUnavailable {
        channel_id: String,
        channel_name: String,
        attempted_streams: usize,
        reason: String,
        at: DateTime<Utc>,
    },
    LiveTvSourceAlert {
        source_id: String,
        source_name: String,
        alert_kind: String,
        detail: String,
        #[serde(default)]
        expires_at: Option<DateTime<Utc>>,
        at: DateTime<Utc>,
    },
    LiveTvEpgSynced {
        epg_source_id: String,
        source_name: String,
        channels_seen: usize,
        programmes_upserted: usize,
        pruned: usize,
        duration_ms: u64,
        at: DateTime<Utc>,
    },
    LiveTvSessionChanged {
        channel_id: String,
        channel_name: String,
        client_session_id: String,
        action: String,
        client_count: usize,
        at: DateTime<Utc>,
    },
    LiveTvTelemetryTick {
        active_channels: usize,
        active_clients: usize,
        total_bitrate_bps: u64,
        at: DateTime<Utc>,
    },
    LiveTvDvrCompleted {
        recording_id: String,
        title: String,
        target_kind: String,
        output_path: String,
        at: DateTime<Utc>,
    },
    LiveTvVodDownloaded {
        download_id: String,
        title: String,
        vod_kind: String,
        output_path: String,
        at: DateTime<Utc>,
    },
    TransferDelta {
        instance_id: String,
        updated: Vec<TransferInfo>,
        removed: Vec<String>,
        server_state: Option<QbitServerState>,
        at: DateTime<Utc>,
    },
    ClientHealthChanged {
        instance_id: String,
        backend: TransferBackendKind,
        state: QbitSyncStateKind,
        vpn_health: Option<QbitVpnHealth>,
        detail: Option<String>,
        at: DateTime<Utc>,
    },
}

pub const RECENT_HISTORY_CAP: usize = 64;

#[derive(Clone)]
pub struct EventBus {
    tx: broadcast::Sender<MonarrEvent>,
    recent: Arc<RwLock<VecDeque<MonarrEvent>>>,
}

impl EventBus {
    pub fn new(capacity: usize) -> Self {
        let (tx, _) = broadcast::channel(capacity.max(64));
        Self {
            tx,
            recent: Arc::new(RwLock::new(VecDeque::with_capacity(RECENT_HISTORY_CAP))),
        }
    }

    pub fn publish(&self, mut event: MonarrEvent) {
        // Shared history, websocket subscribers and notifications all use this
        // bus. Discard scoped events before either storage or live delivery.
        match &event {
            MonarrEvent::FileImported { kind, .. }
            | MonarrEvent::CatalogItemAdded { kind, .. }
            | MonarrEvent::CatalogItemDeleted { kind, .. }
            | MonarrEvent::MediaProbed { kind, .. }
            | MonarrEvent::TransferFailed {
                kind: Some(kind), ..
            }
            | MonarrEvent::MediaRequested { kind, .. }
            | MonarrEvent::MediaRequestUpdated { kind, .. }
            | MonarrEvent::MediaIssueReported { kind, .. }
            | MonarrEvent::MediaIssueResolved { kind, .. }
                if kind.is_restricted() =>
            {
                return
            }
            _ => {}
        }
        if let MonarrEvent::ReleaseAnnounced { download_url, .. } = &mut event {
            *download_url = crate::secret::redact_url_secrets(download_url);
        }
        // High-frequency progress/telemetry ticks stream live over broadcast without evicting
        // operational history from the bounded 64-slot ring.
        if !matches!(
            event,
            MonarrEvent::FeedDownloadProgress { .. }
                | MonarrEvent::LiveTvTelemetryTick { .. }
                | MonarrEvent::TransferDelta { .. }
        ) {
            if let Ok(mut buf) = self.recent.write() {
                while buf.len() >= RECENT_HISTORY_CAP {
                    buf.pop_front();
                }
                buf.push_back(event.clone());
            }
        }
        // Best effort: no subscribers is normal during boot or headless CLI runs.
        let _ = self.tx.send(event);
    }

    pub fn recent(&self, limit: usize) -> Vec<MonarrEvent> {
        if limit == 0 {
            return Vec::new();
        }
        let Ok(buf) = self.recent.read() else {
            return Vec::new();
        };
        buf.iter().rev().take(limit).cloned().collect()
    }

    pub fn subscribe(&self) -> broadcast::Receiver<MonarrEvent> {
        self.tx.subscribe()
    }
}

impl Default for EventBus {
    fn default() -> Self {
        Self::new(1024)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recent_history_is_newest_first_and_bounded() {
        let bus = EventBus::default();
        for idx in 0..(RECENT_HISTORY_CAP + 12) {
            bus.publish(MonarrEvent::NotificationDispatched {
                channel: "test".to_string(),
                event_kind: format!("ev-{idx}"),
                dry_run: true,
                tier: None,
                severity: None,
                at: Utc::now(),
            });
        }

        let all = bus.recent(100);
        assert_eq!(all.len(), RECENT_HISTORY_CAP);
        match &all[0] {
            MonarrEvent::NotificationDispatched { event_kind, .. } => {
                assert_eq!(event_kind, &format!("ev-{}", RECENT_HISTORY_CAP + 11));
            }
            other => panic!("unexpected event: {other:?}"),
        }
        match &all[RECENT_HISTORY_CAP - 1] {
            MonarrEvent::NotificationDispatched { event_kind, .. } => {
                assert_eq!(event_kind, "ev-12");
            }
            other => panic!("unexpected event: {other:?}"),
        }

        assert_eq!(bus.recent(5).len(), 5);
        assert!(bus.recent(0).is_empty());
    }

    #[test]
    fn release_announced_redacts_download_url_on_publish_and_recent() {
        let bus = EventBus::default();
        let mut rx = bus.subscribe();
        bus.publish(MonarrEvent::ReleaseAnnounced {
            source: "racer:btn".into(),
            tracker: "btn".into(),
            title: "Show.S01E01".into(),
            download_url: "https://tracker.example/dl?id=1&passkey=secret_pk_123&authkey=ak999"
                .into(),
            size_bytes: 1024,
            is_freeleech: true,
            announce_id: None,
            filter_id: None,
            target_catalog: None,
            category_override: None,
            at: Utc::now(),
        });

        let ev_rx = rx.try_recv().unwrap();
        let ev_recent = bus.recent(1).into_iter().next().unwrap();
        for ev in [ev_rx, ev_recent] {
            match ev {
                MonarrEvent::ReleaseAnnounced { download_url, .. } => {
                    assert!(!download_url.contains("secret_pk_123"));
                    assert!(!download_url.contains("ak999"));
                    assert!(download_url.contains("passkey=REDACTED"));
                }
                other => panic!("unexpected event: {other:?}"),
            }
        }
    }

    #[test]
    fn feed_download_progress_is_not_stored_in_recent_ring() {
        let bus = EventBus::default();
        let mut rx = bus.subscribe();
        bus.publish(MonarrEvent::FeedDownloadProgress {
            source_kind: "youtube".into(),
            item_id: "vid1".into(),
            channel_id: Some("ch1".into()),
            title: "Episode".into(),
            stage: "downloading".into(),
            percent: Some(42.5),
            downloaded_bytes: 1024,
            total_bytes: Some(2048),
            speed_bps: Some(512),
            eta_secs: Some(2),
            at: Utc::now(),
        });
        assert!(rx.try_recv().is_ok());
        assert!(bus.recent(10).is_empty());
    }

    #[test]
    fn livetv_telemetry_tick_is_not_stored_in_recent_ring() {
        let bus = EventBus::default();
        let mut rx = bus.subscribe();
        bus.publish(MonarrEvent::LiveTvTelemetryTick {
            active_channels: 2,
            active_clients: 5,
            total_bitrate_bps: 12_500_000,
            at: Utc::now(),
        });
        assert!(matches!(
            rx.try_recv().unwrap(),
            MonarrEvent::LiveTvTelemetryTick {
                active_channels: 2,
                active_clients: 5,
                ..
            }
        ));
        assert!(bus.recent(10).is_empty());
    }
}
