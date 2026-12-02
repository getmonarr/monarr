use crate::types::{MediaKind, ModuleId, ModuleState, TransferBackendKind};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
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
}

#[derive(Clone)]
pub struct EventBus {
    tx: broadcast::Sender<MonarrEvent>,
}

impl EventBus {
    pub fn new(capacity: usize) -> Self {
        let (tx, _) = broadcast::channel(capacity.max(64));
        Self { tx }
    }

    pub fn publish(&self, event: MonarrEvent) {
        // Best effort: no subscribers is normal during boot or headless CLI runs.
        let _ = self.tx.send(event);
    }

    pub fn subscribe(&self) -> broadcast::Receiver<MonarrEvent> {
        self.tx.subscribe()
    }
}

impl Default for EventBus {
    fn default() -> Self {
        Self::new(512)
    }
}
