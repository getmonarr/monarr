use monarr_core::{
    normalize_incident_slug, EventBus, ModuleId, ModuleState, MonarrConfig, MonarrEvent,
};
use monarr_kernel::ControlPlane;
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;
use tracing::warn;

#[derive(Debug, Clone)]
pub struct AutoIncident {
    pub fingerprint: String,
    pub severity: &'static str,
    pub event_type: &'static str,
    pub title: String,
    pub summary: String,
    pub raw_event: Value,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutoResolution {
    pub fingerprint: String,
    pub reason: String,
}

pub fn classify_recovery_resolution(event: &MonarrEvent) -> Option<AutoResolution> {
    match event {
        MonarrEvent::ModuleStateChanged {
            module,
            state: ModuleState::Running,
            ..
        } => Some(AutoResolution {
            fingerprint: format!("module_failed:{module}"),
            reason: format!("Module '{module}' recovered to Running"),
        }),
        MonarrEvent::IndexerHealthChanged {
            indexer_id,
            healthy: true,
            reason,
            ..
        } => Some(AutoResolution {
            fingerprint: format!("indexer_down:{indexer_id}"),
            reason: reason
                .clone()
                .unwrap_or_else(|| format!("Indexer '{indexer_id}' recovered healthy")),
        }),
        _ => None,
    }
}

pub fn classify_warning_incident(event: &MonarrEvent) -> Option<AutoIncident> {
    let raw_event = serde_json::to_value(event).unwrap_or_else(|_| json!({}));
    match event {
        MonarrEvent::ModuleStateChanged {
            module,
            state: ModuleState::Failed,
            detail,
            ..
        } => Some(AutoIncident {
            fingerprint: format!("module_failed:{module}"),
            severity: "critical",
            event_type: "module_state_changed",
            title: format!("Module Fault: {module}"),
            summary: detail
                .clone()
                .unwrap_or_else(|| format!("Module '{module}' transitioned to Failed")),
            raw_event,
        }),
        MonarrEvent::IndexerHealthChanged {
            indexer_id,
            healthy: false,
            reason,
            ..
        } => Some(AutoIncident {
            fingerprint: format!("indexer_down:{indexer_id}"),
            severity: "warning",
            event_type: "indexer_health_changed",
            title: format!("Indexer Down: {indexer_id}"),
            summary: reason
                .clone()
                .unwrap_or_else(|| format!("Indexer '{indexer_id}' circuit opened")),
            raw_event,
        }),
        MonarrEvent::GuardianAction {
            info_hash,
            action,
            reason,
            ..
        } => {
            let a = action.to_ascii_lowercase();
            if a == "btn_account_alert"
                || a.contains("alert")
                || a.contains("error")
                || a.contains("fail")
            {
                Some(AutoIncident {
                    fingerprint: format!("guardian:{a}:{info_hash}"),
                    severity: "warning",
                    event_type: "guardian_action",
                    title: if a == "btn_account_alert" {
                        format!("Guardian BTN Alert ({info_hash})")
                    } else {
                        format!("Guardian Alert: {action}")
                    },
                    summary: reason.clone(),
                    raw_event,
                })
            } else {
                None
            }
        }
        MonarrEvent::ReleaseBlocklisted {
            release_title,
            reason,
            ..
        } => Some(AutoIncident {
            fingerprint: format!("blocklist:{}", normalize_incident_slug(reason)),
            severity: "warning",
            event_type: "release_blocklisted",
            title: format!("Release Blocklisted: {release_title}"),
            summary: reason.clone(),
            raw_event,
        }),
        MonarrEvent::PostProcessCompleted {
            module: ModuleId::Integrity,
            catalog_item_id,
            summary,
            ..
        } => {
            if !summary.to_ascii_lowercase().contains("0 failed") {
                Some(AutoIncident {
                    fingerprint: format!("integrity:{catalog_item_id}"),
                    severity: "warning",
                    event_type: "post_process_completed",
                    title: format!("Integrity Failure: {catalog_item_id}"),
                    summary: summary.clone(),
                    raw_event,
                })
            } else {
                None
            }
        }
        MonarrEvent::RetentionEvaluated {
            blocked_by_safety: true,
            reason,
            ..
        } => Some(AutoIncident {
            fingerprint: format!("retention_blocked:{}", normalize_incident_slug(reason)),
            severity: "warning",
            event_type: "retention_evaluated",
            title: "Retention Blocked by Safety Guard".to_string(),
            summary: reason.clone(),
            raw_event,
        }),
        _ => None,
    }
}

pub struct AutoTriageLimiter {
    cooldown: Duration,
    max_per_hour: usize,
    last_seen: HashMap<String, Instant>,
    recent_dispatches: VecDeque<Instant>,
}

impl AutoTriageLimiter {
    pub fn new(cooldown: Duration, max_per_hour: usize) -> Self {
        Self {
            cooldown,
            max_per_hour,
            last_seen: HashMap::new(),
            recent_dispatches: VecDeque::new(),
        }
    }

    pub fn update_limits(&mut self, cooldown: Duration, max_per_hour: usize) {
        self.cooldown = cooldown;
        self.max_per_hour = max_per_hour;
    }

    pub fn allow(&mut self, fingerprint: &str, now: Instant) -> bool {
        if self.max_per_hour == 0 {
            return false;
        }
        let hour = Duration::from_secs(3600);
        while let Some(&front) = self.recent_dispatches.front() {
            if now.saturating_duration_since(front) >= hour {
                self.recent_dispatches.pop_front();
            } else {
                break;
            }
        }
        if self.recent_dispatches.len() >= self.max_per_hour {
            return false;
        }
        if let Some(&prev) = self.last_seen.get(fingerprint) {
            if now.saturating_duration_since(prev) < self.cooldown {
                return false;
            }
        }
        self.last_seen.insert(fingerprint.to_string(), now);
        self.recent_dispatches.push_back(now);
        true
    }
}

pub fn spawn_auto_triage_watcher(
    events: EventBus,
    config: Arc<RwLock<MonarrConfig>>,
    control: Arc<dyn ControlPlane>,
    cancel: CancellationToken,
) {
    tokio::spawn(async move {
        let mut rx = events.subscribe();
        let initial_web = config.read().await.web.clone();
        let mut limiter = AutoTriageLimiter::new(
            Duration::from_secs(initial_web.assistant_triage_cooldown_secs.max(10)),
            initial_web.assistant_triage_max_per_hour,
        );
        let http = match reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
        {
            Ok(c) => c,
            Err(e) => {
                warn!(error = %e, "failed to build auto-triage HTTP client");
                return;
            }
        };

        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                recv = rx.recv() => {
                    let ev = match recv {
                        Ok(ev) => ev,
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                            warn!(skipped, "auto-triage event receiver lagged");
                            continue;
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    };

                    if let Some(res) = classify_recovery_resolution(&ev) {
                        let web_cfg = config.read().await.web.clone();
                        if let Some(base_url) = web_cfg
                            .assistant_url
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(ToOwned::to_owned)
                        {
                            let client = http.clone();
                            tokio::spawn(async move {
                                let url = format!("{}/v1/incidents/resolve", base_url.trim_end_matches('/'));
                                let _ = client
                                    .post(&url)
                                    .json(&json!({
                                        "fingerprint": res.fingerprint,
                                        "resolution_reason": res.reason,
                                    }))
                                    .send()
                                    .await;
                            });
                        }
                        continue;
                    }

                    let Some(incident) = classify_warning_incident(&ev) else {
                        continue;
                    };

                    let web_cfg = config.read().await.web.clone();
                    if !web_cfg.assistant_auto_triage {
                        continue;
                    }
                    let Some(base_url) = web_cfg
                        .assistant_url
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToOwned::to_owned)
                    else {
                        continue;
                    };

                    limiter.update_limits(
                        Duration::from_secs(web_cfg.assistant_triage_cooldown_secs.max(10)),
                        web_cfg.assistant_triage_max_per_hour,
                    );
                    if !limiter.allow(&incident.fingerprint, Instant::now()) {
                        continue;
                    }

                    let events_clone = events.clone();
                    let control_clone = Arc::clone(&control);
                    let client = http.clone();
                    let auto_repair = web_cfg.assistant_auto_repair;
                    let cooldown_secs = web_cfg.assistant_triage_cooldown_secs;
                    tokio::spawn(async move {
                        let modules = control_clone.list_modules().await;
                        let recent_events = events_clone.recent(15);
                        let payload = json!({
                            "fingerprint": incident.fingerprint,
                            "severity": incident.severity,
                            "event_type": incident.event_type,
                            "title": incident.title,
                            "summary": incident.summary,
                            "raw_event": incident.raw_event,
                            "recent_events": recent_events,
                            "diagnostics_snapshot": {
                                "modules": modules,
                            },
                            "auto_repair": auto_repair,
                            "cooldown_secs": cooldown_secs,
                            "async_mode": true,
                        });
                        let url = format!("{}/v1/auto-remediate", base_url.trim_end_matches('/'));
                        if let Err(err) = client.post(&url).json(&payload).send().await {
                            warn!(error = %err, url = %url, "failed dispatching auto-triage incident to assistant sidecar");
                        }
                    });
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use monarr_core::{MediaKind, TransferBackendKind};
    use std::path::PathBuf;

    #[test]
    fn classifies_warning_and_fault_events_and_ignores_routine_activity() {
        let now = Utc::now();

        let mod_fail = classify_warning_incident(&MonarrEvent::ModuleStateChanged {
            module: ModuleId::Racer,
            state: ModuleState::Failed,
            detail: Some("IRC socket reset".into()),
            at: now,
        })
        .expect("module failure should classify");
        assert_eq!(mod_fail.severity, "critical");
        assert_eq!(mod_fail.fingerprint, "module_failed:racer");

        let idx_down = classify_warning_incident(&MonarrEvent::IndexerHealthChanged {
            indexer_id: "btn-rpc".into(),
            healthy: false,
            reason: Some("HTTP 502".into()),
            at: now,
        })
        .expect("indexer down should classify");
        assert_eq!(idx_down.severity, "warning");
        assert_eq!(idx_down.fingerprint, "indexer_down:btn-rpc");

        let btn_alert = classify_warning_incident(&MonarrEvent::GuardianAction {
            info_hash: "broadcasthe.net".into(),
            action: "btn_account_alert".into(),
            dry_run: true,
            reason: "9h BTN heartbeat".into(),
            at: now,
        })
        .expect("btn_account_alert should classify");
        assert_eq!(btn_alert.fingerprint, "guardian:btn_account_alert:broadcasthe.net");

        let integrity_bad = classify_warning_incident(&MonarrEvent::PostProcessCompleted {
            module: ModuleId::Integrity,
            catalog_item_id: "sonarr:42".into(),
            media_file_id: "f1".into(),
            dry_run: false,
            summary: "2 failed header checks".into(),
            at: now,
        })
        .expect("integrity failure should classify");
        assert_eq!(integrity_bad.fingerprint, "integrity:sonarr:42");

        let blocklist = classify_warning_incident(&MonarrEvent::ReleaseBlocklisted {
            info_hash: "abc".into(),
            catalog_item_id: None,
            release_title: "Show.S01E01".into(),
            reason: "Corrupt archive!".into(),
            at: now,
        })
        .expect("blocklist should classify");
        assert_eq!(blocklist.fingerprint, "blocklist:corrupt-archive");

        let retention = classify_warning_incident(&MonarrEvent::RetentionEvaluated {
            catalog_item_id: "radarr:9".into(),
            dry_run: true,
            blocked_by_safety: true,
            reason: "Active HnR lock".into(),
            at: now,
        })
        .expect("retention safety block should classify");
        assert_eq!(retention.fingerprint, "retention_blocked:active-hnr-lock");

        // Ignored routine events:
        assert!(classify_warning_incident(&MonarrEvent::ModuleStateChanged {
            module: ModuleId::Racer,
            state: ModuleState::Running,
            detail: None,
            at: now,
        })
        .is_none());

        assert!(classify_warning_incident(&MonarrEvent::GuardianAction {
            info_hash: "deadbeef".into(),
            action: "would_prune".into(),
            dry_run: true,
            reason: "seeding requirements satisfied".into(),
            at: now,
        })
        .is_none());

        assert!(classify_warning_incident(&MonarrEvent::FileImported {
            catalog_item_id: "sonarr:1".into(),
            kind: MediaKind::Tv,
            source_path: PathBuf::from("/a"),
            dest_path: PathBuf::from("/b"),
            hardlinked: true,
            at: now,
        })
        .is_none());

        assert!(classify_warning_incident(&MonarrEvent::ReleaseAnnounced {
            source: "irc".into(),
            tracker: "btn".into(),
            title: "Show.S01E01".into(),
            download_url: "https://example.invalid/1".into(),
            size_bytes: 123,
            is_freeleech: true,
            at: now,
        })
        .is_none());

        assert!(classify_warning_incident(&MonarrEvent::PostProcessCompleted {
            module: ModuleId::Integrity,
            catalog_item_id: "library".into(),
            media_file_id: "".into(),
            dry_run: false,
            summary: "100 checked, 0 failed".into(),
            at: now,
        })
        .is_none());

        assert!(classify_warning_incident(&MonarrEvent::TransferAdded {
            info_hash: "aa".into(),
            name: "x".into(),
            backend: TransferBackendKind::Qbittorrent,
            at: now,
        })
        .is_none());
    }

    #[test]
    fn limiter_enforces_cooldown_and_hourly_cap() {
        let t0 = Instant::now();
        let mut lim = AutoTriageLimiter::new(Duration::from_secs(600), 2);

        assert!(lim.allow("fp-a", t0));
        // Cooldown blocks same fingerprint
        assert!(!lim.allow("fp-a", t0 + Duration::from_secs(120)));
        // Different fingerprint allowed up to hourly cap
        assert!(lim.allow("fp-b", t0 + Duration::from_secs(120)));
        // Hourly cap (2) blocks third distinct fingerprint
        assert!(!lim.allow("fp-c", t0 + Duration::from_secs(240)));

        // After 1 hour window expires, new dispatches are allowed again
        assert!(lim.allow("fp-a", t0 + Duration::from_secs(3601)));
    }

    #[test]
    fn recovery_events_produce_matching_resolution_fingerprints() {
        let now = Utc::now();
        let mod_rec = classify_recovery_resolution(&MonarrEvent::ModuleStateChanged {
            module: ModuleId::Racer,
            state: ModuleState::Running,
            detail: None,
            at: now,
        })
        .expect("running module should resolve failure fingerprint");
        assert_eq!(mod_rec.fingerprint, "module_failed:racer");

        let idx_rec = classify_recovery_resolution(&MonarrEvent::IndexerHealthChanged {
            indexer_id: "btn-rpc".into(),
            healthy: true,
            reason: None,
            at: now,
        })
        .expect("healthy indexer should resolve indexer_down fingerprint");
        assert_eq!(idx_rec.fingerprint, "indexer_down:btn-rpc");
    }
}
