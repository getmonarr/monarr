//! Local, diagnosis-only incidents. A single supervised consumer drains durable
//! work. An interrupted investigation requires an explicit retry after restart.
use super::*;
use chrono::Utc;
use monarr_core::config::WebConfig;
use monarr_kernel::control::{IncidentCommand, ReviewedIncidentAction};
use monarr_web::scrub_diagnostic;
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, Notify};
use uuid::Uuid;

const KEY: &str = "assistant.incidents.v1";
const MAX_RECORDS: usize = 64;
const MAX_ACTIVE: usize = 16;
const DEFAULT_INVESTIGATION_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(100);

pub(super) struct NativeIncidents {
    session: Uuid,
    writer: Mutex<()>,
    wake: Notify,
    #[cfg(test)]
    investigation_timeout: std::sync::Mutex<Option<std::time::Duration>>,
    #[cfg(test)]
    pause_background_worker: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    auth_breaker_override: std::sync::atomic::AtomicBool,
}

impl Default for NativeIncidents {
    fn default() -> Self {
        Self {
            session: Uuid::new_v4(),
            writer: Mutex::new(()),
            wake: Notify::new(),
            #[cfg(test)]
            investigation_timeout: std::sync::Mutex::new(None),
            #[cfg(test)]
            pause_background_worker: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            auth_breaker_override: std::sync::atomic::AtomicBool::new(false),
        }
    }
}

fn is_auth_breaker_value_open(raw: &str) -> bool {
    let v = raw.trim();
    !v.is_empty()
        && !v.eq_ignore_ascii_case("0")
        && !v.eq_ignore_ascii_case("false")
        && !v.eq_ignore_ascii_case("no")
        && !v.eq_ignore_ascii_case("off")
}

impl NativeIncidents {
    fn investigation_timeout(&self) -> std::time::Duration {
        #[cfg(test)]
        if let Some(custom) = *self
            .investigation_timeout
            .lock()
            .unwrap_or_else(|e| e.into_inner())
        {
            return custom;
        }
        DEFAULT_INVESTIGATION_TIMEOUT
    }

    fn is_auth_breaker_open(&self) -> bool {
        #[cfg(test)]
        if self
            .auth_breaker_override
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return true;
        }
        std::env::var("AGY_AUTH_BREAKER_OPEN")
            .ok()
            .is_some_and(|raw| is_auth_breaker_value_open(&raw))
    }
}

#[derive(Serialize, Deserialize, Default)]
struct History {
    session: String,
    starts: Vec<i64>,
    items: Vec<Incident>,
}

#[derive(Serialize, Deserialize, PartialEq, Eq, Clone, Copy)]
#[serde(rename_all = "snake_case")]
enum Stage {
    Queued,
    Researching,
    Diagnosed,
    Resolved,
    Failed,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IncidentReview {
    status: Stage,
    updated_at: String,
    pr_number: u64,
    head_sha: String,
}

impl IncidentReview {
    fn parse(value: Value) -> Result<Self> {
        let invalid = || MonarrError::Parse("Invalid incident review details.".into());
        if !value["status"].is_string() {
            return Err(invalid());
        }
        let review: Self = serde_json::from_value(value).map_err(|_| invalid())?;
        if review.pr_number != 0
            || !review.head_sha.is_empty()
            || chrono::DateTime::parse_from_rfc3339(&review.updated_at).is_err()
        {
            return Err(invalid());
        }
        Ok(review)
    }
}

fn default_approved_revision() -> u64 {
    1
}

#[derive(Serialize, Deserialize)]
struct Incident {
    id: String,
    fingerprint: String,
    event_type: String,
    severity: String,
    title: String,
    summary: String,
    created_at: String,
    updated_at: String,
    updated_at_epoch: i64,
    occurrences: u64,
    dismissed: bool,
    status: Stage,
    verdict: Option<Value>,
    error: Option<String>,
    resolution_reason: Option<String>,
    diagnose_model: String,
    // Previous records always carry an Ollama address. A rules-only claim
    // has no address and is pinned to the built-in ruleset version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    address: Option<std::net::SocketAddr>,
    manual: bool,
    #[serde(default = "default_approved_revision")]
    approved_revision: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    approval_expires_at_epoch: Option<i64>,
}

fn field(req: &Value, keys: &[&str], default: &str, limit: usize) -> Result<String> {
    let raw = keys
        .iter()
        .filter_map(|key| req[key].as_str())
        .map(str::trim)
        .find(|s| !s.is_empty())
        .unwrap_or(default);
    if raw.len() > 12_000 {
        return Err(MonarrError::Parse("oversized incident field".into()));
    }
    Ok(scrub_diagnostic(raw).chars().take(limit).collect())
}

impl Incident {
    fn active(&self) -> bool {
        matches!(self.status, Stage::Queued | Stage::Researching)
    }

    fn touch(&mut self) {
        let now = Utc::now();
        self.updated_at = now.to_rfc3339();
        self.updated_at_epoch = now.timestamp();
    }

    fn fail(&mut self, reason: &str) {
        self.status = Stage::Failed;
        self.error = Some(scrub_diagnostic(reason).chars().take(500).collect());
        self.touch();
    }

    fn view(&self) -> Value {
        let mut item = json!(self);
        item.as_object_mut()
            .expect("incident record")
            .remove("address");
        item.as_object_mut()
            .expect("incident record")
            .remove("manual");
        item["backend"] = json!(if self.address.is_some() {
            "ollama"
        } else {
            "builtin"
        });
        item["native_incident"] = json!(true);
        item["auto_repair"] = json!(false);
        item["repo_synced"] = json!(false);
        item
    }
}

#[derive(PartialEq, Eq)]
enum Backend {
    Builtin,
    Ollama(monarr_core::config::LocalDiagnostics),
}

impl Backend {
    fn name(&self) -> &str {
        match self {
            Self::Builtin => monarr_web::BUILTIN_DIAGNOSIS_VERSION,
            Self::Ollama(cfg) => &cfg.model,
        }
    }

    fn address(&self) -> Option<std::net::SocketAddr> {
        match self {
            Self::Builtin => None,
            Self::Ollama(cfg) => Some(cfg.address),
        }
    }
}

fn model(cfg: &WebConfig) -> Result<Backend> {
    cfg.validate_builtin_diagnosis()?;
    if cfg.assistant_builtin_diagnosis {
        return Ok(Backend::Builtin);
    }
    cfg.assistant_ollama
        .as_ref()
        .filter(|_| cfg.assistant_native_incidents && !cfg.assistant_auto_repair)
        .cloned()
        .map(Backend::Ollama)
        .ok_or_else(|| {
            MonarrError::Policy(
                "Native incidents require built-in diagnosis or local Ollama and disabled auto-repair.".into(),
            )
        })
}

impl History {
    fn recover(&mut self, session: Uuid) {
        if self.session != session.to_string() {
            self.session = session.to_string();
            for incident in self.items.iter_mut().filter(|i| i.active()) {
                // A read can project the interruption before the next write.
                // Preserve the last durable timestamp so polling cannot extend
                // the cooldown on an interrupted investigation.
                incident.status = Stage::Failed;
                incident.error =
                    Some("Investigation interrupted by restart. Retry explicitly.".into());
            }
        }
    }

    fn reserve(&mut self, cfg: &WebConfig) -> Result<()> {
        let now = Utc::now().timestamp();
        self.starts.retain(|&ts| now.saturating_sub(ts) < 3600);
        if self.starts.len() >= cfg.assistant_triage_max_per_hour.min(256)
            || self.items.iter().filter(|i| i.active()).count() >= MAX_ACTIVE
        {
            return Err(MonarrError::RateLimited {
                retry_after_ms: 60_000,
            });
        }
        self.starts.push(now);
        Ok(())
    }

    fn apply(&mut self, cmd: IncidentCommand, cfg: &WebConfig) -> Result<Value> {
        let backend = model(cfg)?;
        let not_found = || MonarrError::NotFound("unknown local incident".into());
        match cmd {
            IncidentCommand::List { include_dismissed } => Ok(json!({
                "ok":true, "auto_triage_enabled":cfg.assistant_auto_triage, "auto_repair_enabled":false,
                "allow_ui_merge":false,"active_count":self.items.iter().filter(|i|i.active()).count(),
                "queue_depth":self.items.iter().filter(|i|i.status==Stage::Queued).count(),
                "incidents":self.items.iter().filter(|i|include_dismissed || !i.dismissed).map(Incident::view).collect::<Vec<_>>()
            })),
            IncidentCommand::Submit(req) => {
                if !req.is_object() || req["async_mode"] == false {
                    return Err(MonarrError::Parse(
                        "local incidents require asynchronous submission".into(),
                    ));
                }
                if req["apply"] == true || req["auto_repair"] == true {
                    return Err(MonarrError::Policy(
                        "local incidents cannot apply repairs".into(),
                    ));
                }
                let force = req["force"] == true;
                if !cfg.assistant_auto_triage && !force {
                    return Ok(json!({"ok":true,"skipped":"disabled"}));
                }
                // Only absent fields use defaults. An invalid deadline must
                // never silently grant an investigation unlimited time.
                let approved_revision = match req.get("approved_revision") {
                    None => default_approved_revision(),
                    Some(value) => value.as_u64().filter(|&r| r > 0).ok_or_else(|| {
                        MonarrError::Parse("approved_revision must be a positive integer".into())
                    })?,
                };
                let approval_expires_at_epoch = req
                    .get("approval_expires_at_epoch")
                    .map(|value| {
                        value.as_i64().ok_or_else(|| {
                            MonarrError::Parse(
                                "approval_expires_at_epoch must be a Unix timestamp in seconds"
                                    .into(),
                            )
                        })
                    })
                    .transpose()?;
                let event_type = field(&req, &["event_type", "source"], "warning", 64)?;
                let title = field(&req, &["title", "route_or_tab"], &event_type, 160)?;
                let summary = field(&req, &["summary", "message"], "", 2000)?;
                if title.is_empty() || (summary.is_empty() && title == "warning") {
                    return Err(MonarrError::Parse("missing incident details".into()));
                }
                let fingerprint = field(
                    &req,
                    &["fingerprint"],
                    &format!("{event_type}:{title}"),
                    120,
                )?;
                let now = Utc::now();
                if let Some(item) = self.items.iter_mut().find(|i| {
                    i.fingerprint == fingerprint
                        && (i.active()
                            || (!force
                                && !i.dismissed
                                && i.status != Stage::Resolved
                                && (now.timestamp().saturating_sub(i.updated_at_epoch).max(0)
                                    as u64)
                                    < cfg.assistant_triage_cooldown_secs))
                }) {
                    item.occurrences = item.occurrences.saturating_add(1);
                    item.touch();
                    return Ok(json!({"ok":true,"deduped":true,"incident":item.view()}));
                }
                self.reserve(cfg)?;
                if self.items.len() >= MAX_RECORDS {
                    let pos = self.items.iter().rposition(|i| !i.active()).ok_or(
                        MonarrError::RateLimited {
                            retry_after_ms: 60_000,
                        },
                    )?;
                    self.items.remove(pos);
                }
                let severity = match req["severity"]
                    .as_str()
                    .unwrap_or_default()
                    .to_ascii_lowercase()
                    .as_str()
                {
                    "critical" => "critical",
                    "info" => "info",
                    _ => "warning",
                };
                let item = Incident {
                    id: format!("inc-{}", Uuid::new_v4().simple()),
                    fingerprint,
                    event_type,
                    title,
                    summary,
                    severity: severity.into(),
                    created_at: now.to_rfc3339(),
                    updated_at: now.to_rfc3339(),
                    updated_at_epoch: now.timestamp(),
                    occurrences: req["count"].as_u64().unwrap_or(1).max(1),
                    dismissed: false,
                    status: Stage::Queued,
                    verdict: None,
                    error: None,
                    resolution_reason: None,
                    diagnose_model: backend.name().to_owned(),
                    address: backend.address(),
                    manual: force,
                    approved_revision,
                    approval_expires_at_epoch,
                };
                let result = json!({"ok":true,"queued":true,"incident":item.view()});
                self.items.insert(0, item);
                Ok(result)
            }
            IncidentCommand::Reviewed {
                id,
                action,
                expected,
            } => {
                let review = IncidentReview::parse(expected)?;
                let item = self
                    .items
                    .iter()
                    .find(|i| i.id == id)
                    .ok_or_else(not_found)?;
                if item.dismissed
                    || item.status != review.status
                    || item.updated_at != review.updated_at
                {
                    return Ok(json!({
                        "ok": false, "conflict": true, "error": "Incident changed. Review it again."
                    }));
                }
                // The writer lock covers both the comparison and the original action.
                let command = match action {
                    ReviewedIncidentAction::Retry => IncidentCommand::Retry(id),
                    ReviewedIncidentAction::Dismiss => IncidentCommand::Dismiss(Some(id)),
                };
                self.apply(command, cfg)
            }
            IncidentCommand::Dismiss(id) => {
                let mut matched = false;
                for i in self
                    .items
                    .iter_mut()
                    .filter(|i| id.as_ref().is_none_or(|id| i.id == *id))
                {
                    matched = true;
                    i.dismissed = true;
                    if i.active() {
                        i.status = Stage::Resolved;
                    }
                    i.approved_revision = i.approved_revision.saturating_add(1);
                    i.touch();
                }
                if !matched && id.is_some() {
                    return Err(not_found());
                }
                Ok(json!({"ok":true,"dismissed":true}))
            }
            IncidentCommand::Retry(id) => {
                let pos = self
                    .items
                    .iter()
                    .position(|i| i.id == id)
                    .ok_or_else(not_found)?;
                if self.items[pos].active() {
                    return Ok(
                        json!({"ok":false,"conflict":true,"error":"Incident is already in progress"}),
                    );
                }
                self.reserve(cfg)?;
                let mut item = self.items.remove(pos);
                item.status = Stage::Queued;
                item.dismissed = false;
                item.verdict = None;
                item.error = None;
                item.resolution_reason = None;
                item.diagnose_model = backend.name().to_owned();
                item.address = backend.address();
                item.manual = true;
                item.approved_revision = item.approved_revision.saturating_add(1);
                item.approval_expires_at_epoch = None;
                item.touch();
                let result = json!({"ok":true,"queued":true,"incident":item.view()});
                self.items.insert(0, item);
                Ok(result)
            }
            IncidentCommand::Resolve {
                fingerprint,
                reason,
            } => {
                let fp: String = scrub_diagnostic(&fingerprint).chars().take(120).collect();
                if fp.is_empty() {
                    return Err(MonarrError::Parse("missing fingerprint".into()));
                }
                let mut count = 0;
                for i in self
                    .items
                    .iter_mut()
                    .filter(|i| i.fingerprint == fp && i.status != Stage::Resolved)
                {
                    i.status = Stage::Resolved;
                    i.resolution_reason =
                        Some(scrub_diagnostic(&reason).chars().take(300).collect());
                    i.approved_revision = i.approved_revision.saturating_add(1);
                    i.touch();
                    count += 1;
                }
                Ok(json!({"ok":true,"resolved_count":count}))
            }
        }
    }
}

impl MonarrRuntime {
    // The daemon is the sole writer of this bounded KV entry. Keep read,
    // state transition and SQLite commit together. Never hold a lock over HTTP.
    async fn incident_history(&self) -> Result<History> {
        let mut history = match self.db.get_kv(KEY).await? {
            None => History::default(),
            Some(value) => serde_json::from_value::<History>(value)
                .map_err(|_| MonarrError::Database("invalid incident history".into()))?,
        };
        history.recover(self.incidents.session);
        Ok(history)
    }

    pub(super) async fn handle_incident(&self, cmd: IncidentCommand) -> Result<Value> {
        let _writer = self.incidents.writer.lock().await;
        let web = self.config.read().await.web.clone();
        model(&web)?;
        let read = matches!(cmd, IncidentCommand::List { .. });
        if !read {
            self.ensure_mutations_allowed("assistant_incident").await?;
            if self.core_cancel.is_cancelled() {
                return Err(MonarrError::Policy("runtime is stopping".into()));
            }
        }
        let mut history = self.incident_history().await?;
        let answer = history.apply(cmd, &web)?;
        if !read
            && answer["ok"] == true
            && answer["skipped"].is_null()
            && answer["resolved_count"] != 0
        {
            self.db.set_kv(KEY, &json!(history)).await?;
            if answer["queued"] == true {
                self.incidents.wake.notify_one();
            }
        }
        Ok(answer)
    }

    pub(super) async fn incident_worker(self: Arc<Self>) {
        loop {
            // The periodic check also handles a caller disconnecting between
            // the actor committing a submission and the wake-up notification.
            tokio::select! {
                biased;
                _ = self.core_cancel.cancelled() => break,
                _ = self.incidents.wake.notified() => {},
                _ = tokio::time::sleep(std::time::Duration::from_secs(30)) => {},
            }
            loop {
                #[cfg(test)]
                if self
                    .incidents
                    .pause_background_worker
                    .load(std::sync::atomic::Ordering::SeqCst)
                {
                    break;
                }
                let result = tokio::select! {
                    biased;
                    _ = self.core_cancel.cancelled() => return,
                    result = self.next_investigation() => result,
                };
                match result {
                    Ok(true) => continue,
                    Ok(false) => break,
                    Err(_) => {
                        tracing::warn!("native incident state unavailable");
                        break;
                    }
                }
            }
        }
    }

    async fn next_investigation(&self) -> Result<bool> {
        let (id, claimed_revision, input, backend) = {
            let _writer = self.incidents.writer.lock().await;
            let cfg = self.config.read().await;
            let Ok(backend) = model(&cfg.web) else {
                return Ok(false);
            };
            if cfg.general.lock_runtime_mutations {
                return Ok(false);
            }
            let automatic = cfg.web.assistant_auto_triage;
            drop(cfg);
            let mut history = self.incident_history().await?;
            let Some(item) = history
                .items
                .iter_mut()
                .rev()
                .find(|i| i.status == Stage::Queued)
            else {
                return Ok(false);
            };
            if self.incidents.is_auth_breaker_open() {
                item.fail(
                    "Auth breaker open (AGY_AUTH_BREAKER_OPEN). Retry explicitly after recovery.",
                );
                let fingerprint = item.fingerprint.clone();
                let summary = item
                    .error
                    .clone()
                    .unwrap_or_else(|| "Auth breaker open".into());
                self.db.set_kv(KEY, &json!(history)).await?;
                self.events
                    .publish(monarr_core::MonarrEvent::AutoRemediationUpdated {
                        fingerprint,
                        stage: "failed".into(),
                        summary,
                        plan_excerpt: None,
                        branch: None,
                        pr_url: None,
                        at: Utc::now(),
                    });
                return Ok(true);
            }
            if item
                .approval_expires_at_epoch
                .is_some_and(|exp| Utc::now().timestamp() >= exp)
            {
                item.fail("Local diagnosis approval expired. Retry explicitly.");
                self.db.set_kv(KEY, &json!(history)).await?;
                return Ok(true);
            }
            if item.diagnose_model != backend.name()
                || item.address != backend.address()
                || (!item.manual && !automatic)
            {
                item.fail("Local diagnosis settings changed. Retry explicitly.");
                self.db.set_kv(KEY, &json!(history)).await?;
                return Ok(true);
            }
            item.status = Stage::Researching;
            item.touch();
            let id = item.id.clone();
            let claimed_revision = item.approved_revision;
            let input = json!({"topic":item.title,"note":item.summary,"what":item.event_type});
            self.db.set_kv(KEY, &json!(history)).await?;
            (id, claimed_revision, input, backend)
        };
        let timed = tokio::time::timeout(self.incidents.investigation_timeout(), async {
            match &backend {
                Backend::Builtin => monarr_web::builtin_assessment(&input),
                Backend::Ollama(cfg) => monarr_web::local_assessment(cfg, &input, true).await,
            }
        })
        .await;
        let _writer = self.incidents.writer.lock().await;
        let mut history = self.incident_history().await?;
        // A dismissal, retry or recovery may have won the race while the
        // model was running. Only the claimed investigation can complete.
        let Some(item) = history
            .items
            .iter_mut()
            .find(|i| i.id == id && i.status == Stage::Researching)
        else {
            return Ok(true);
        };
        let cfg = self.config.read().await;
        let valid_cfg = !cfg.general.lock_runtime_mutations
            && (item.manual || cfg.web.assistant_auto_triage)
            && model(&cfg.web).is_ok_and(|current| current == backend);
        drop(cfg);
        let valid_revision = item.approved_revision == claimed_revision;
        let approval_expired = item
            .approval_expires_at_epoch
            .is_some_and(|exp| Utc::now().timestamp() >= exp);
        let breaker_open = self.incidents.is_auth_breaker_open();
        match timed {
            Ok(Ok(text)) if valid_cfg && valid_revision && !approval_expired && !breaker_open => {
                let scrubbed: String = scrub_diagnostic(&text).chars().take(3000).collect();
                item.status = Stage::Diagnosed;
                item.verdict = Some(json!({"root_cause": scrubbed, "auto_repair": false}));
                item.touch();
            }
            Ok(Ok(_)) if breaker_open => {
                item.fail(
                    "Auth breaker open (AGY_AUTH_BREAKER_OPEN). Retry explicitly after recovery.",
                );
            }
            Ok(Ok(_)) if approval_expired => {
                item.fail("Local diagnosis approval expired. Retry explicitly.");
            }
            Ok(Ok(_)) => {
                item.fail("Local diagnosis approval or configuration changed. Retry explicitly.");
            }
            Err(_) => {
                item.fail("Local diagnosis timed out. Retry explicitly.");
            }
            Ok(Err(_)) => {
                item.fail("Local diagnosis failed or configuration changed. Retry explicitly.");
            }
        }
        let event = monarr_core::MonarrEvent::AutoRemediationUpdated {
            fingerprint: item.fingerprint.clone(),
            stage: if item.status == Stage::Diagnosed {
                "diagnosed"
            } else {
                "failed"
            }
            .into(),
            summary: item
                .error
                .clone()
                .unwrap_or_else(|| "Local diagnosis ready for review".into()),
            plan_excerpt: None,
            branch: None,
            pr_url: None,
            at: Utc::now(),
        };
        self.db.set_kv(KEY, &json!(history)).await?;
        self.events.publish(event);
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use monarr_core::config::LocalDiagnostics;
    use IncidentCommand::*;

    fn config() -> WebConfig {
        WebConfig {
            assistant_native_incidents: true,
            assistant_ollama: Some(LocalDiagnostics {
                address: "127.0.0.1:11434".parse().unwrap(),
                model: "fixture".into(),
            }),
            assistant_triage_max_per_hour: 2,
            assistant_auto_repair: false,
            assistant_auto_triage: true,
            ..Default::default()
        }
    }

    #[test]
    fn local_incident_malformed_approval_cannot_enter_the_queue() {
        let cfg = config();
        let mut history = History::default();
        for request in [
            json!({"title":"disk","approved_revision":0}),
            json!({"title":"disk","approved_revision":"1"}),
            json!({"title":"disk","approval_expires_at_epoch":"1"}),
            json!({"title":"disk","approval_expires_at_epoch":null}),
            json!({"title":"disk","approval_expires_at_epoch":u64::MAX}),
        ] {
            assert!(matches!(
                history.apply(Submit(request), &cfg),
                Err(MonarrError::Parse(_))
            ));
        }
        assert!(history.starts.is_empty());
        assert!(history.items.is_empty());
    }

    #[test]
    fn local_incident_recurrence_is_new_and_consumes_budget() -> Result<()> {
        let cfg = config();
        let mut history = History::default();
        let fault = || Submit(json!({"title":"offline","fingerprint":"indexer_down:one"}));
        let recover = || Resolve {
            fingerprint: "indexer_down:one".into(),
            reason: "healthy".into(),
        };
        let first = history.apply(fault(), &cfg)?;
        assert_eq!(history.apply(recover(), &cfg)?["resolved_count"], 1);
        let next = history.apply(fault(), &cfg)?;
        assert_eq!(next["queued"], true);
        assert_ne!(first["incident"]["id"], next["incident"]["id"]);
        assert_eq!(history.items[1].view()["status"], "resolved");
        assert_eq!(history.apply(recover(), &cfg)?["resolved_count"], 1);
        assert!(matches!(
            history.apply(fault(), &cfg),
            Err(MonarrError::RateLimited { .. })
        ));
        Ok(())
    }

    #[test]
    fn local_incident_review_rejects_stale_actions_before_retry_budget() -> Result<()> {
        let cfg = config();
        let mut history = History::default();
        let first = history.apply(Submit(json!({"title":"Queue stalled"})), &cfg)?;
        assert_eq!(first["incident"]["native_incident"], true);
        let id = first["incident"]["id"].as_str().unwrap();
        let reviewed = |action, expected| Reviewed {
            id: id.into(),
            action,
            expected,
        };
        let snapshot = |item: &Incident| {
            json!({
                "status": item.status, "updated_at": item.updated_at,
                "pr_number": 0, "head_sha": ""
            })
        };
        history.items[0].fail("Interrupted");
        let current = snapshot(&history.items[0]);
        let mut stale = current.clone();
        stale["updated_at"] = json!("2000-01-01T00:00:00Z");
        assert_eq!(
            history.apply(reviewed(ReviewedIncidentAction::Retry, stale), &cfg)?["conflict"],
            true
        );
        let mut changed = current.clone();
        changed["status"] = json!("diagnosed");
        assert_eq!(
            history.apply(reviewed(ReviewedIncidentAction::Dismiss, changed), &cfg)?["conflict"],
            true
        );
        let mut invalid = current.clone();
        invalid["pr_number"] = json!(1);
        assert!(matches!(
            history.apply(reviewed(ReviewedIncidentAction::Retry, invalid), &cfg),
            Err(MonarrError::Parse(_))
        ));
        assert_eq!(history.starts.len(), 1);
        assert_eq!(history.items[0].error.as_deref(), Some("Interrupted"));
        assert!(!history.items[0].dismissed);
        assert_eq!(
            history.apply(reviewed(ReviewedIncidentAction::Retry, current), &cfg)?["queued"],
            true
        );
        let queued = snapshot(&history.items[0]);
        assert_eq!(
            history.apply(reviewed(ReviewedIncidentAction::Dismiss, queued), &cfg)?["dismissed"],
            true
        );
        let dismissed = snapshot(&history.items[0]);
        assert_eq!(
            history.apply(reviewed(ReviewedIncidentAction::Retry, dismissed), &cfg)?["conflict"],
            true
        );
        Ok(())
    }

    #[test]
    fn local_incident_recovery_preserves_budget_and_requires_manual_retry() -> Result<()> {
        let cfg = config();
        let mut history = History::default();
        let req = || {
            Submit(
                json!({"title":"Playback stalled","fingerprint":"play","summary":"api_key=hidden","raw_event":{"key":"hidden"}}),
            )
        };
        let first = history.apply(req(), &cfg)?;
        let id = first["incident"]["id"].as_str().unwrap().to_owned();
        assert_eq!(history.apply(req(), &cfg)?["incident"]["occurrences"], 2);
        assert_eq!(history.apply(Retry(id.clone()), &cfg)?["conflict"], true);
        assert!(!json!(history).to_string().contains("hidden"));
        let mut restored: History = serde_json::from_value(json!(history)).unwrap();
        restored.recover(Uuid::new_v4());
        assert_eq!(restored.items[0].updated_at, history.items[0].updated_at);
        assert_eq!(
            restored.apply(
                List {
                    include_dismissed: false
                },
                &cfg
            )?["active_count"],
            0
        );
        assert_eq!(restored.apply(Retry(id.clone()), &cfg)?["queued"], true);
        restored.apply(Dismiss(Some(id.clone())), &cfg)?;
        assert_eq!(
            restored.apply(
                List {
                    include_dismissed: false
                },
                &cfg
            )?["incidents"],
            json!([])
        );
        assert!(matches!(
            restored.apply(Retry(id), &cfg),
            Err(MonarrError::RateLimited { .. })
        ));
        assert!(restored.apply(Submit(json!({"apply":true})), &cfg).is_err());
        Ok(())
    }

    struct TempDirGuard(std::path::PathBuf);
    impl TempDirGuard {
        fn new(prefix: &str) -> Self {
            let p = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4()));
            std::fs::create_dir_all(&p).expect("create temp dir");
            Self(p)
        }
    }
    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    static TEST_LOCK: std::sync::LazyLock<tokio::sync::Mutex<()>> =
        std::sync::LazyLock::new(|| tokio::sync::Mutex::new(()));

    struct LoopbackReply {
        status_line: &'static str,
        body: String,
        delay: Option<std::time::Duration>,
        gate: Option<(Arc<Notify>, Arc<Notify>)>,
    }

    struct LoopbackFixture {
        addr: std::net::SocketAddr,
        hits: Arc<std::sync::atomic::AtomicUsize>,
        task: tokio::task::JoinHandle<()>,
    }

    impl Drop for LoopbackFixture {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    async fn read_http_request(stream: &mut tokio::net::TcpStream) {
        use tokio::io::AsyncReadExt;
        let mut buf = Vec::with_capacity(2048);
        let mut chunk = [0u8; 1024];
        let mut header_end = None;
        while header_end.is_none() {
            let Ok(n) = stream.read(&mut chunk).await else {
                return;
            };
            if n == 0 {
                return;
            }
            buf.extend_from_slice(&chunk[..n]);
            header_end = buf.windows(4).position(|w| w == b"\r\n\r\n").map(|p| p + 4);
            if buf.len() > 64 * 1024 {
                return;
            }
        }
        let end = header_end.unwrap_or(buf.len());
        let headers = String::from_utf8_lossy(&buf[..end]);
        let content_len = headers
            .lines()
            .find_map(|line| {
                let (name, val) = line.split_once(':')?;
                name.trim()
                    .eq_ignore_ascii_case("content-length")
                    .then(|| val.trim().parse::<usize>().ok())
                    .flatten()
            })
            .unwrap_or(0);
        while buf.len() < end + content_len {
            let Ok(n) = stream.read(&mut chunk).await else {
                return;
            };
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
        }
    }

    async fn spawn_loopback_model<F>(handler: F) -> LoopbackFixture
    where
        F: Fn(usize) -> LoopbackReply + Send + Sync + 'static,
    {
        use tokio::io::AsyncWriteExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let addr = listener.local_addr().expect("loopback addr");
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_task = Arc::clone(&hits);
        let handler = Arc::new(handler);
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let hits_conn = Arc::clone(&hits_task);
                let handler_conn = Arc::clone(&handler);
                tokio::spawn(async move {
                    read_http_request(&mut stream).await;
                    let idx = hits_conn.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let reply = handler_conn(idx);
                    if let Some((in_flight, release)) = reply.gate {
                        in_flight.notify_one();
                        release.notified().await;
                    }
                    if let Some(delay) = reply.delay {
                        tokio::time::sleep(delay).await;
                    }
                    let raw = format!(
                        "HTTP/1.1 {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        reply.status_line,
                        reply.body.len(),
                        reply.body
                    );
                    let _ = stream.write_all(raw.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        LoopbackFixture { addr, hits, task }
    }

    async fn build_incident_runtime(
        dir: &std::path::Path,
        addr: std::net::SocketAddr,
    ) -> Arc<MonarrRuntime> {
        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = dir.to_path_buf();
        cfg.general.db_path = Some(dir.join("monarr.db"));
        cfg.general.lock_runtime_mutations = false;
        cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
        cfg.web.assistant_native_incidents = true;
        cfg.web.assistant_auto_repair = false;
        cfg.web.assistant_auto_triage = true;
        cfg.web.assistant_triage_max_per_hour = 16;
        cfg.web.assistant_ollama = Some(LocalDiagnostics {
            address: addr,
            model: "fixture".into(),
        });
        let rt = MonarrRuntime::build(cfg).await.expect("build runtime");
        rt.incidents
            .pause_background_worker
            .store(true, std::sync::atomic::Ordering::SeqCst);
        rt
    }

    #[tokio::test]
    async fn builtin_diagnosis_claims_are_local_private_and_require_approval() -> Result<()> {
        let _guard = TEST_LOCK.lock().await;
        let tmp = TempDirGuard::new("monarr-builtin-incidents");
        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = tmp.0.clone();
        cfg.general.db_path = Some(tmp.0.join("monarr.db"));
        cfg.general.lock_runtime_mutations = false;
        let sink = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        cfg.web.assistant_url = Some(format!("http://{}", sink.local_addr()?));
        cfg.web.assistant_native_incidents = true;
        cfg.web.assistant_builtin_diagnosis = true;
        cfg.web.assistant_auto_triage = false;
        cfg.web.assistant_triage_max_per_hour = 8;
        let rt = MonarrRuntime::build(cfg)
            .await
            .expect("build local incident runtime");
        rt.incidents
            .pause_background_worker
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let setup = rt.onboarding_status().await?;
        assert_eq!(setup["assistant"]["health"]["backend"], "builtin");
        assert_eq!(setup["assistant"]["ready"], true);
        assert!(setup["assistant"]["url"].is_null());
        assert_eq!(rt.onboarding_test_summary().await?["ok"], false);
        let mut input = json!({
            "title":"Storage alert", "summary":"ENOSPC. Bearer hidden_secret_123", "fingerprint":"disk"
        });
        assert_eq!(
            rt.assistant_incident(Submit(input.clone())).await?["skipped"],
            "disabled"
        );
        input["force"] = json!(true);
        let submitted = rt.assistant_incident(Submit(input)).await?;
        assert_eq!(submitted["incident"]["backend"], "builtin");
        assert!(rt.next_investigation().await?);
        let listed = rt
            .assistant_incident(List {
                include_dismissed: false,
            })
            .await?;
        let inc = &listed["incidents"][0];
        assert_eq!(inc["status"], "diagnosed");
        assert_eq!(inc["diagnose_model"], monarr_web::BUILTIN_DIAGNOSIS_VERSION);
        assert!(inc["verdict"]["root_cause"]
            .as_str()
            .unwrap()
            .contains("free space"));
        assert_eq!(inc["auto_repair"], false);
        assert_eq!(inc["repo_synced"], false);
        let durable = rt.db.get_kv(KEY).await?.unwrap();
        assert!(!durable.to_string().contains("hidden_secret_123"));
        assert!(durable["items"][0].get("address").is_none());
        let expired = json!({"title":"Expired", "fingerprint":"expired","force":true,"approval_expires_at_epoch":1});
        rt.assistant_incident(Submit(expired)).await?;
        assert!(rt.next_investigation().await?);
        let failed = rt
            .assistant_incident(List {
                include_dismissed: false,
            })
            .await?;
        assert_eq!(failed["incidents"][0]["status"], "failed");
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(25), sink.accept())
                .await
                .is_err()
        );
        rt.core_cancel.cancel();
        Ok(())
    }

    #[tokio::test]
    async fn local_incident_worker_diagnoses_without_writes_and_scrubs_secrets() -> Result<()> {
        let _guard = TEST_LOCK.lock().await;
        let fixture = spawn_loopback_model(|_| LoopbackReply {
            status_line: "200 OK",
            body: json!({
                "done": true,
                "response": "Check disk queue. api_key=hidden_secret_123"
            })
            .to_string(),
            delay: None,
            gate: None,
        })
        .await;
        let tmp = TempDirGuard::new("monarr-p16d-ok");
        let rt = build_incident_runtime(&tmp.0, fixture.addr).await;

        let submitted = rt
            .assistant_incident(Submit(json!({
                "title": "Queue stalled",
                "summary": "Bearer hidden_secret_123",
                "fingerprint": "p16d:ok"
            })))
            .await?;
        assert_eq!(submitted["queued"], true);
        assert_eq!(submitted["incident"]["approved_revision"], 1);

        assert!(rt.next_investigation().await?);
        assert!(!rt.next_investigation().await?);
        assert_eq!(fixture.hits.load(std::sync::atomic::Ordering::SeqCst), 1);

        let listed = rt
            .assistant_incident(List {
                include_dismissed: false,
            })
            .await?;
        let inc = &listed["incidents"][0];
        assert_eq!(inc["status"], "diagnosed");
        assert_eq!(inc["auto_repair"], false);
        assert_eq!(inc["repo_synced"], false);
        assert_eq!(inc["verdict"]["auto_repair"], false);
        assert!(inc["verdict"]["root_cause"]
            .as_str()
            .unwrap_or("")
            .contains("Check disk queue."));
        assert!(!json!(listed).to_string().contains("hidden_secret_123"));
        let raw_kv = rt.db.get_kv(KEY).await?.expect("incident kv");
        assert!(!raw_kv.to_string().contains("hidden_secret_123"));
        rt.shutdown(std::time::Duration::from_secs(5)).await;
        Ok(())
    }

    #[tokio::test]
    async fn local_incident_worker_rejects_delayed_reply_after_approval_or_status_change(
    ) -> Result<()> {
        let _guard = TEST_LOCK.lock().await;
        let in_flight = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let in_flight_cb = Arc::clone(&in_flight);
        let release_cb = Arc::clone(&release);
        let fixture = spawn_loopback_model(move |_| LoopbackReply {
            status_line: "200 OK",
            body: json!({"done": true, "response": "late reply"}).to_string(),
            delay: None,
            gate: Some((Arc::clone(&in_flight_cb), Arc::clone(&release_cb))),
        })
        .await;
        let tmp = TempDirGuard::new("monarr-p16d-race");
        let rt = build_incident_runtime(&tmp.0, fixture.addr).await;

        // 1) Explicit approved_revision changed while model reply is delayed.
        let sub1 = rt
            .assistant_incident(Submit(json!({
                "title": "Revision race",
                "summary": "timeout spike",
                "fingerprint": "p16d:rev"
            })))
            .await?;
        let id1 = sub1["incident"]["id"].as_str().unwrap().to_owned();
        let rt_task = Arc::clone(&rt);
        let worker = tokio::spawn(async move { rt_task.next_investigation().await });
        in_flight.notified().await;
        {
            let _writer = rt.incidents.writer.lock().await;
            let mut history = rt.incident_history().await?;
            let item = history.items.iter_mut().find(|i| i.id == id1).unwrap();
            item.approved_revision = item.approved_revision.saturating_add(1);
            rt.db.set_kv(KEY, &json!(history)).await?;
        }
        release.notify_one();
        assert!(worker.await.unwrap()?);
        let listed = rt
            .assistant_incident(List {
                include_dismissed: false,
            })
            .await?;
        let inc1 = listed["incidents"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["id"] == id1)
            .unwrap();
        assert_eq!(inc1["status"], "failed");
        assert!(inc1["verdict"].is_null());

        // 2) Status changed via Dismiss while model reply is delayed.
        let sub2 = rt
            .assistant_incident(Submit(json!({
                "title": "Dismiss race",
                "summary": "transient",
                "fingerprint": "p16d:dismiss"
            })))
            .await?;
        let id2 = sub2["incident"]["id"].as_str().unwrap().to_owned();
        let rt_task = Arc::clone(&rt);
        let worker = tokio::spawn(async move { rt_task.next_investigation().await });
        in_flight.notified().await;
        rt.assistant_incident(Dismiss(Some(id2.clone()))).await?;
        release.notify_one();
        assert!(worker.await.unwrap()?);
        let listed_all = rt
            .assistant_incident(List {
                include_dismissed: true,
            })
            .await?;
        let inc2 = listed_all["incidents"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["id"] == id2)
            .unwrap();
        assert_eq!(inc2["status"], "resolved");
        assert_eq!(inc2["dismissed"], true);
        assert!(inc2["verdict"].is_null());

        // 3) Policy/approval config changed (auto_repair enabled) while model reply is delayed.
        let sub3 = rt
            .assistant_incident(Submit(json!({
                "title": "Policy race",
                "summary": "disk full",
                "fingerprint": "p16d:policy"
            })))
            .await?;
        let id3 = sub3["incident"]["id"].as_str().unwrap().to_owned();
        let rt_task = Arc::clone(&rt);
        let worker = tokio::spawn(async move { rt_task.next_investigation().await });
        in_flight.notified().await;
        rt.config.write().await.web.assistant_auto_repair = true;
        release.notify_one();
        assert!(worker.await.unwrap()?);
        rt.config.write().await.web.assistant_auto_repair = false;
        let listed = rt
            .assistant_incident(List {
                include_dismissed: false,
            })
            .await?;
        let inc3 = listed["incidents"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["id"] == id3)
            .unwrap();
        assert_eq!(inc3["status"], "failed");
        assert!(inc3["verdict"].is_null());
        assert_eq!(fixture.hits.load(std::sync::atomic::Ordering::SeqCst), 3);
        rt.shutdown(std::time::Duration::from_secs(5)).await;
        Ok(())
    }

    #[tokio::test]
    async fn local_incident_worker_timeout_requires_explicit_retry_and_never_auto_retries(
    ) -> Result<()> {
        let _guard = TEST_LOCK.lock().await;
        let fixture = spawn_loopback_model(|_| LoopbackReply {
            status_line: "200 OK",
            body: json!({"done": true, "response": "too late"}).to_string(),
            delay: Some(std::time::Duration::from_millis(250)),
            gate: None,
        })
        .await;
        let tmp = TempDirGuard::new("monarr-p16d-timeout");
        let rt = build_incident_runtime(&tmp.0, fixture.addr).await;
        *rt.incidents
            .investigation_timeout
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(std::time::Duration::from_millis(50));

        rt.assistant_incident(Submit(json!({
            "title": "Slow model",
            "summary": "hanging response",
            "fingerprint": "p16d:timeout"
        })))
        .await?;

        assert!(rt.next_investigation().await?);
        assert!(!rt.next_investigation().await?);
        assert_eq!(fixture.hits.load(std::sync::atomic::Ordering::SeqCst), 1);

        let listed = rt
            .assistant_incident(List {
                include_dismissed: false,
            })
            .await?;
        let inc = &listed["incidents"][0];
        assert_eq!(inc["status"], "failed");
        assert!(inc["verdict"].is_null());
        assert!(inc["error"].as_str().unwrap_or("").contains("timed out"));
        rt.shutdown(std::time::Duration::from_secs(5)).await;
        Ok(())
    }

    #[tokio::test]
    async fn local_incident_worker_simulated_breaker_exit_78_and_restart_require_explicit_retry(
    ) -> Result<()> {
        let _guard = TEST_LOCK.lock().await;
        let fixture = spawn_loopback_model(|idx| {
            if idx == 0 {
                LoopbackReply {
                    status_line: "503 Service Unavailable",
                    body: json!({
                        "ok": false,
                        "exit_code": 78,
                        "error": "sidecar breaker open: Bearer sk-hidden78"
                    })
                    .to_string(),
                    delay: None,
                    gate: None,
                }
            } else {
                LoopbackReply {
                    status_line: "200 OK",
                    body: json!({"done": true, "response": "Recovered diagnosis"}).to_string(),
                    delay: None,
                    gate: None,
                }
            }
        })
        .await;
        let tmp = TempDirGuard::new("monarr-p16d-exit78");
        let rt = build_incident_runtime(&tmp.0, fixture.addr).await;

        let sub = rt
            .assistant_incident(Submit(json!({
                "title": "Sidecar exit 78",
                "summary": "auth breaker tripped",
                "fingerprint": "p16d:exit78"
            })))
            .await?;
        let id = sub["incident"]["id"].as_str().unwrap().to_owned();

        assert!(rt.next_investigation().await?);
        assert!(!rt.next_investigation().await?);
        assert_eq!(fixture.hits.load(std::sync::atomic::Ordering::SeqCst), 1);

        let listed = rt
            .assistant_incident(List {
                include_dismissed: false,
            })
            .await?;
        let inc = &listed["incidents"][0];
        assert_eq!(inc["status"], "failed");
        assert!(inc["verdict"].is_null());
        assert!(!json!(listed).to_string().contains("hidden78"));
        let raw_kv = rt.db.get_kv(KEY).await?.expect("incident kv");
        assert!(!raw_kv.to_string().contains("hidden78"));

        // Simulate an interrupted investigation across daemon restart:
        // mark it Researching in SQLite, drop runtime, and build a new runtime.
        {
            let _writer = rt.incidents.writer.lock().await;
            let mut history = rt.incident_history().await?;
            let item = history.items.iter_mut().find(|i| i.id == id).unwrap();
            item.status = Stage::Researching;
            rt.db.set_kv(KEY, &json!(history)).await?;
        }
        rt.shutdown(std::time::Duration::from_secs(5)).await;
        drop(rt);

        let rt2 = build_incident_runtime(&tmp.0, fixture.addr).await;
        assert!(!rt2.next_investigation().await?);
        assert_eq!(fixture.hits.load(std::sync::atomic::Ordering::SeqCst), 1);

        let interrupted = rt2
            .assistant_incident(List {
                include_dismissed: false,
            })
            .await?;
        assert_eq!(interrupted["incidents"][0]["status"], "failed");
        assert!(interrupted["incidents"][0]["error"]
            .as_str()
            .unwrap_or("")
            .contains("Retry explicitly"));

        // Only explicit Retry re-queues and allows the next investigation to run.
        let retried = rt2.assistant_incident(Retry(id)).await?;
        assert_eq!(retried["queued"], true);
        assert_eq!(retried["incident"]["approved_revision"], 2);
        assert!(rt2.next_investigation().await?);
        assert_eq!(fixture.hits.load(std::sync::atomic::Ordering::SeqCst), 2);
        let done = rt2
            .assistant_incident(List {
                include_dismissed: false,
            })
            .await?;
        assert_eq!(done["incidents"][0]["status"], "diagnosed");
        assert_eq!(
            done["incidents"][0]["verdict"]["root_cause"],
            "Recovered diagnosis"
        );
        rt2.shutdown(std::time::Duration::from_secs(5)).await;
        Ok(())
    }

    #[tokio::test]
    async fn local_incident_worker_enforces_approval_expiry_concurrency_cancellation_and_auth_breaker_stop(
    ) -> Result<()> {
        let _guard = TEST_LOCK.lock().await;
        assert!(!is_auth_breaker_value_open(""));
        assert!(!is_auth_breaker_value_open("0"));
        assert!(!is_auth_breaker_value_open("false"));
        assert!(!is_auth_breaker_value_open("OFF"));
        assert!(is_auth_breaker_value_open("1"));
        assert!(is_auth_breaker_value_open("true"));
        assert!(is_auth_breaker_value_open("open"));

        let in_flight = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let in_flight_cb = Arc::clone(&in_flight);
        let release_cb = Arc::clone(&release);
        let fixture = spawn_loopback_model(move |idx| LoopbackReply {
            status_line: "200 OK",
            body: json!({"done": true, "response": format!("Diagnosis #{idx}")}).to_string(),
            delay: None,
            gate: if idx == 0 {
                Some((Arc::clone(&in_flight_cb), Arc::clone(&release_cb)))
            } else {
                None
            },
        })
        .await;
        let tmp = TempDirGuard::new("monarr-p16d-controls");
        let rt = build_incident_runtime(&tmp.0, fixture.addr).await;

        // 1) Auth breaker open (AGY_AUTH_BREAKER_OPEN) stops before calling provider (0 hits).
        rt.incidents
            .auth_breaker_override
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let sub_breaker = rt
            .assistant_incident(Submit(json!({
                "title": "Breaker open",
                "summary": "auth breaker active",
                "fingerprint": "p16d:breaker-env"
            })))
            .await?;
        let breaker_id = sub_breaker["incident"]["id"].as_str().unwrap().to_owned();
        assert!(rt.next_investigation().await?);
        assert!(!rt.next_investigation().await?);
        assert_eq!(fixture.hits.load(std::sync::atomic::Ordering::SeqCst), 0);
        let listed = rt
            .assistant_incident(List {
                include_dismissed: false,
            })
            .await?;
        assert_eq!(listed["incidents"][0]["status"], "failed");
        assert!(listed["incidents"][0]["error"]
            .as_str()
            .unwrap_or("")
            .contains("AGY_AUTH_BREAKER_OPEN"));
        rt.incidents
            .auth_breaker_override
            .store(false, std::sync::atomic::Ordering::SeqCst);

        // 2) Pre-expired approval fails closed before calling provider (still 0 hits).
        let sub_expired = rt
            .assistant_incident(Submit(json!({
                "title": "Expired approval",
                "summary": "stale approval window",
                "fingerprint": "p16d:expired",
                "approval_expires_at_epoch": Utc::now().timestamp() - 10
            })))
            .await?;
        let expired_id = sub_expired["incident"]["id"].as_str().unwrap().to_owned();
        assert!(rt.next_investigation().await?);
        assert_eq!(fixture.hits.load(std::sync::atomic::Ordering::SeqCst), 0);
        let listed = rt
            .assistant_incident(List {
                include_dismissed: false,
            })
            .await?;
        let exp_inc = listed["incidents"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["id"] == expired_id)
            .unwrap();
        assert_eq!(exp_inc["status"], "failed");
        assert!(exp_inc["error"]
            .as_str()
            .unwrap_or("")
            .contains("approval expired"));

        // 3) Concurrency + in-flight approval expiry: two concurrent workers claim only once,
        //    and expiring approval while model reply is delayed discards verdict fail-closed.
        let sub_race = rt
            .assistant_incident(Submit(json!({
                "title": "Concurrent race",
                "summary": "single claim check",
                "fingerprint": "p16d:concurrent",
                "approval_expires_at_epoch": Utc::now().timestamp() + 300
            })))
            .await?;
        let race_id = sub_race["incident"]["id"].as_str().unwrap().to_owned();
        let rt_a = Arc::clone(&rt);
        let rt_b = Arc::clone(&rt);
        let w1 = tokio::spawn(async move { rt_a.next_investigation().await });
        in_flight.notified().await;
        // Second concurrent worker finds nothing left to claim -> Ok(false), no duplicate provider hit.
        assert!(!rt_b.next_investigation().await?);
        assert_eq!(fixture.hits.load(std::sync::atomic::Ordering::SeqCst), 1);
        // Expire approval while w1 is in flight.
        {
            let _writer = rt.incidents.writer.lock().await;
            let mut history = rt.incident_history().await?;
            let item = history.items.iter_mut().find(|i| i.id == race_id).unwrap();
            item.approval_expires_at_epoch = Some(Utc::now().timestamp() - 1);
            rt.db.set_kv(KEY, &json!(history)).await?;
        }
        release.notify_one();
        assert!(w1.await.unwrap()?);
        let listed = rt
            .assistant_incident(List {
                include_dismissed: false,
            })
            .await?;
        let race_inc = listed["incidents"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["id"] == race_id)
            .unwrap();
        assert_eq!(race_inc["status"], "failed");
        assert!(race_inc["verdict"].is_null());
        assert!(race_inc["error"]
            .as_str()
            .unwrap_or("")
            .contains("approval expired"));

        // 4) Explicit Retry after breaker clears succeeds (hit #2).
        let retried = rt.assistant_incident(Retry(breaker_id.clone())).await?;
        assert_eq!(retried["queued"], true);
        assert!(rt.next_investigation().await?);
        assert_eq!(fixture.hits.load(std::sync::atomic::Ordering::SeqCst), 2);
        let listed = rt
            .assistant_incident(List {
                include_dismissed: false,
            })
            .await?;
        let ok_inc = listed["incidents"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["id"] == breaker_id)
            .unwrap();
        assert_eq!(ok_inc["status"], "diagnosed");
        assert_eq!(ok_inc["verdict"]["root_cause"], "Diagnosis #1");

        // 5) Cancellation rejects new submissions and retries fail-closed while runtime is stopping.
        rt.core_cancel.cancel();
        let cancel_err = rt
            .assistant_incident(Submit(json!({
                "title": "During shutdown",
                "summary": "should fail closed",
                "fingerprint": "p16d:cancel"
            })))
            .await
            .unwrap_err();
        assert!(
            matches!(cancel_err, MonarrError::Policy(_)),
            "expected Policy on cancelled runtime, got {cancel_err:?}"
        );
        rt.shutdown(std::time::Duration::from_secs(5)).await;
        Ok(())
    }
}
