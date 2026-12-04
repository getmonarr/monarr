use crate::types::{MediaKind, ModuleId, ModuleState, TransferBackendKind};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use tokio::sync::broadcast;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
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
        at: DateTime<Utc>,
    },
    TransferAdded {
        info_hash: String,
        name: String,
        backend: TransferBackendKind,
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
    HuntTriggered {
        module: ModuleId,
        catalog_item_id: String,
        indexer_count: usize,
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
        if let MonarrEvent::ReleaseAnnounced { download_url, .. } = &mut event {
            *download_url = crate::secret::redact_url_secrets(download_url);
        }
        if let Ok(mut buf) = self.recent.write() {
            while buf.len() >= RECENT_HISTORY_CAP {
                buf.pop_front();
            }
            buf.push_back(event.clone());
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
}
