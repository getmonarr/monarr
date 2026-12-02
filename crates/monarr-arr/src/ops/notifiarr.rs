use crate::ArrEcosystemRegistry;
use async_trait::async_trait;
use chrono::Utc;
use monarr_core::config::NotificationsModuleConfig;
use monarr_core::{
    ArrModuleMeta, EventBus, LifecycleCoordinator, Module, ModuleId, MonarrEvent,
    NotificationPayload, Result,
};
use monarr_db::Database;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;
use tracing::debug;

/// Deduplicated event notification router (Notifiarr).
#[derive(Clone)]
pub struct NotificationsEngine {
    cfg: NotificationsModuleConfig,
    db: Database,
    events: EventBus,
    last_sent: Arc<RwLock<HashMap<String, chrono::DateTime<Utc>>>>,
}

impl NotificationsEngine {
    pub fn new(cfg: NotificationsModuleConfig, db: Database, events: EventBus) -> Self {
        Self {
            cfg,
            db,
            events,
            last_sent: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    pub async fn history(&self) -> Result<Vec<NotificationPayload>> {
        let stored = self.db.get_kv("notifiarr_history").await?;
        Ok(stored
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default())
    }

    pub async fn dispatch(
        &self,
        channel: &str,
        event_kind: &str,
        title: &str,
        message: &str,
        dry_run: Option<bool>,
    ) -> Result<Option<NotificationPayload>> {
        let effective_dry = dry_run.unwrap_or(self.cfg.dry_run);
        let now = Utc::now();
        let dedup_key = format!("{channel}:{event_kind}:{title}");
        {
            let mut guard = self.last_sent.write().await;
            if let Some(prev) = guard.get(&dedup_key) {
                let elapsed = (now - *prev).num_seconds().max(0) as u64;
                if elapsed < self.cfg.dedup_window_secs {
                    return Ok(None);
                }
            }
            guard.insert(dedup_key, now);
        }

        let payload = NotificationPayload {
            channel: channel.to_string(),
            event_kind: event_kind.to_string(),
            title: title.to_string(),
            message: message.to_string(),
            dry_run: effective_dry,
            created_at: now,
        };

        let mut hist = self.history().await.unwrap_or_default();
        hist.insert(0, payload.clone());
        hist.truncate(100);
        if let Ok(v) = serde_json::to_value(&hist) {
            let _ = self.db.set_kv("notifiarr_history", &v).await;
        }

        self.events.publish(MonarrEvent::NotificationDispatched {
            channel: channel.to_string(),
            event_kind: event_kind.to_string(),
            dry_run: effective_dry,
            at: now,
        });

        Ok(Some(payload))
    }

    fn format_event(ev: &MonarrEvent) -> Option<(&'static str, String, String)> {
        match ev {
            MonarrEvent::FileImported {
                catalog_item_id,
                dest_path,
                hardlinked,
                ..
            } => Some((
                "file_imported",
                format!("Imported {catalog_item_id}"),
                format!("{} (hardlinked={hardlinked})", dest_path.display()),
            )),
            MonarrEvent::ReleaseBlocklisted {
                release_title,
                reason,
                ..
            } => Some((
                "release_blocklisted",
                format!("Blocklisted {release_title}"),
                reason.clone(),
            )),
            MonarrEvent::MediaRequested {
                title,
                requested_by,
                ..
            } => Some((
                "media_requested",
                format!("Requested: {title}"),
                format!("Requested by {requested_by}"),
            )),
            _ => None,
        }
    }
}

#[async_trait]
impl LifecycleCoordinator for NotificationsEngine {
    fn meta(&self) -> ArrModuleMeta {
        ArrEcosystemRegistry::all_metadata()
            .into_iter()
            .find(|m| m.id == ModuleId::Notifications)
            .expect("notifiarr metadata registered")
    }

    async fn evaluate_dry_run(&self) -> Result<Value> {
        let hist = self.history().await?;
        Ok(json!({
            "dry_run": self.cfg.dry_run,
            "configured_channels": self.cfg.channels.len(),
            "recent_count": hist.len(),
        }))
    }
}

#[async_trait]
impl Module for NotificationsEngine {
    fn id(&self) -> ModuleId {
        ModuleId::Notifications
    }

    fn display_name(&self) -> &'static str {
        "Event Notifications (Notifiarr)"
    }

    fn description(&self) -> &'static str {
        "EventBus notification router with deduplication, redacted secrets, and dry-run log"
    }

    async fn run(&self, cancel: CancellationToken) -> Result<()> {
        let mut rx = self.events.subscribe();
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                recv = rx.recv() => {
                    match recv {
                        Ok(ev) => {
                            if let Some((kind, title, msg)) = Self::format_event(&ev) {
                                let _ = self.dispatch("default", kind, &title, &msg, None).await;
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        }
        debug!("notifiarr module stopped");
        Ok(())
    }
}
