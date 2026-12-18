//! Owned SABnzbd and NZBGet jobs. The Usenet module owns the poller. Listings,
//! inspection and recovery read durable state and never submit or poll a job.
mod files;
mod operations;
mod processing;
mod protocol;

use async_trait::async_trait;
use chrono::Utc;
use monarr_core::{
    config::{UsenetQueueConfig, UsenetQueueDriver},
    usenet_job_id, AddTransferRequest, ClientVersionInfo, DeletePolicy, EventBus, MonarrError,
    MonarrEvent, Result, TransferAction, TransferBackend, TransferBackendKind,
    TransferDeltaCompletion, TransferInfo, TransferSource, TransferState,
};
use monarr_db::Database;
use monarr_kernel::{validate_http_url_with_policy, HttpClientPool, IpScopePolicy};
use protocol::Observation;
use reqwest::{Client, Url};
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

/// Legacy SABnzbd/NZBGet queue backend for isolated test clients only.
#[doc(hidden)]
pub struct UsenetQueueBackend {
    cfg: UsenetQueueConfig,
    db: Database,
    endpoint: Url,
    http: Client,
    auth_blocked: AtomicBool,
    reads_verified: AtomicBool,
    retry_until: std::sync::atomic::AtomicI64,
    // A poll, a control and an add cannot race the same remote identity.
    operations: Mutex<()>,
    events: std::sync::OnceLock<EventBus>,
}

#[derive(Serialize, Deserialize)]
struct Job {
    info: TransferInfo,
    driver: UsenetQueueDriver,
    marker: String,
    /// Recorded before upload, never learned from the remote history.
    #[serde(default)]
    native_hash: Option<String>,
    #[serde(default)]
    nzb_sha256: Option<String>,
    #[serde(default)]
    local_content_sha256: Option<String>,
    /// Narrowest completed SAB grant for this generation. Unlike a content
    /// fingerprint, this survives holds, mount outages and process restarts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    single_output_sha256: Option<String>,
    #[serde(default)]
    route_digest: Option<String>,
    #[serde(default)]
    mount: Option<monarr_core::QueueMount>,
    #[serde(default)]
    submitted_category: Option<String>,
    #[serde(default)]
    pending_category: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    processing: Option<processing::Processing>,
    remote_id: Option<String>,
    fingerprint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    observation_revision: Option<String>,
}

impl Job {
    fn permits_output(&mut self, row: &Observation, remote_root: &Path) -> bool {
        if self.driver != UsenetQueueDriver::Sabnzbd || self.native_hash.is_some() {
            return true;
        }
        let Some(target) = row.destination.as_deref() else {
            return self.single_output_sha256.is_none();
        };
        let path = Path::new(target);
        let marker = std::ffi::OsStr::new(&self.marker);
        // A history response can narrow a directory to a single file, even
        // while the mount is offline. Later history cannot widen that grant
        // or redirect it to another sibling. Never persist a raw remote path.
        if path.file_name() == Some(marker)
            || path.parent().and_then(Path::file_name) != Some(marker)
            || !files::clean(path)
            || !path.starts_with(remote_root)
        {
            return self.single_output_sha256.is_none();
        }
        let digest = hex::encode(ring::digest::digest(
            &ring::digest::SHA256,
            target.as_bytes(),
        ));
        if let Some(old) = &self.single_output_sha256 {
            return old == &digest;
        }
        self.single_output_sha256 = Some(digest);
        true
    }

    fn checkpoint(&self) -> Result<Value> {
        serde_json::to_value(self).map_err(|_| MonarrError::Database("encode Usenet job".into()))
    }

    fn terminal(&self) -> bool {
        matches!(
            self.info.state,
            TransferState::Completed | TransferState::Error
        )
    }

    fn hold(&mut self, reason: &str) {
        self.fingerprint = None;
        self.local_content_sha256 = None;
        self.observation_revision = None;
        self.info.client_state = Some(
            if self.remote_id.is_none() {
                "submission_unknown"
            } else {
                "awaiting_confirmation"
            }
            .into(),
        );
        self.info.error_message = Some(reason.into());
        self.info.state = TransferState::Checking;
    }
}

enum RevisionStatus {
    Valid(String),
    Changed(&'static str),
    StaleGeneration,
}

struct JobGrantSnapshot {
    route_digest: Option<String>,
    category: Option<String>,
    submitted_category: Option<String>,
    pending_category: Option<String>,
    single_output_sha256: Option<String>,
    processing_claimed: bool,
    processing_failure: Option<Value>,
}

impl JobGrantSnapshot {
    fn capture(job: &Job) -> Result<Self> {
        let processing_failure = job
            .processing
            .as_ref()
            .and_then(|p| p.failure())
            .map(serde_json::to_value)
            .transpose()
            .map_err(|_| MonarrError::Database("encode processing proof".into()))?;
        Ok(Self {
            route_digest: job.route_digest.clone(),
            category: job.info.category.clone(),
            submitted_category: job.submitted_category.clone(),
            pending_category: job.pending_category.clone(),
            single_output_sha256: job.single_output_sha256.clone(),
            processing_claimed: job.processing_claimed(),
            processing_failure,
        })
    }

    fn mismatch_reason(&self, checkpoint: &Value, expected_route: &str) -> Option<&'static str> {
        if checkpoint["route_digest"]
            .as_str()
            .is_some_and(|d| d != expected_route)
        {
            return Some("external queue route changed, inspect the original job");
        }
        self.grant_mismatch_reason(checkpoint)
    }

    fn grant_mismatch_reason(&self, checkpoint: &Value) -> Option<&'static str> {
        if checkpoint["route_digest"].as_str() != self.route_digest.as_deref() {
            return Some("external queue route changed, inspect the original job");
        }
        if checkpoint["info"]["category"].as_str() != self.category.as_deref()
            || checkpoint["submitted_category"].as_str() != self.submitted_category.as_deref()
            || checkpoint["pending_category"].as_str() != self.pending_category.as_deref()
        {
            return Some("external queue category changed during verification");
        }
        let db_processing_failure = checkpoint
            .get("processing")
            .and_then(|p| p.get("failure"))
            .filter(|v| !v.is_null());
        if checkpoint["processing"]["claimed"]
            .as_bool()
            .unwrap_or(false)
            != self.processing_claimed
            || db_processing_failure != self.processing_failure.as_ref()
        {
            return Some("processing retry grant withdrawn during verification");
        }
        if checkpoint["single_output_sha256"].as_str() != self.single_output_sha256.as_deref() {
            return Some("external single-file grant changed during verification");
        }
        None
    }
}

impl UsenetQueueBackend {
    async fn save_held(&self, job: &Job) {
        use monarr_db::rusqlite::{params, OptionalExtension};

        let grants = match JobGrantSnapshot::capture(job) {
            Ok(grants) => grants,
            Err(err) => {
                tracing::warn!(
                    instance = %self.cfg.id,
                    info_hash = %job.info.info_hash,
                    error = %err,
                    "failed to snapshot held Usenet job"
                );
                return;
            }
        };
        let instance = self.cfg.id.clone();
        let hash = job.info.info_hash.to_ascii_lowercase();
        let generation = job.info.added_at.to_rfc3339();
        let can_save = self
            .db
            .with_conn(move |conn| {
                let err = |_: monarr_db::rusqlite::Error| {
                    MonarrError::Database("verify Usenet job before holding".into())
                };
                let row: Option<(i64, Option<String>, bool, Option<String>)> = conn
                    .query_row(
                        "SELECT removed, generation, manifest IS NOT NULL, checkpoint
                         FROM usenet_jobs
                         WHERE info_hash=?1 AND instance_id=?2",
                        params![hash, instance],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                    )
                    .optional()
                    .map_err(err)?;
                let Some((removed, db_generation, has_manifest, Some(raw))) = row else {
                    return Ok(false);
                };
                if removed != 0
                    || has_manifest
                    || db_generation.as_deref() != Some(generation.as_str())
                {
                    return Ok(false);
                }
                let checkpoint: Value = serde_json::from_str(&raw).map_err(|_| {
                    MonarrError::Database("invalid external Usenet checkpoint".into())
                })?;
                Ok(grants.grant_mismatch_reason(&checkpoint).is_none())
            })
            .await;
        match can_save {
            Ok(true) => {
                if let Err(err) = self.save(job).await {
                    tracing::warn!(
                        instance = %self.cfg.id,
                        info_hash = %job.info.info_hash,
                        error = %err,
                        "failed to persist held Usenet job"
                    );
                }
            }
            Ok(false) => {
                tracing::warn!(
                    instance = %self.cfg.id,
                    info_hash = %job.info.info_hash,
                    "skipping save_held for stale or modified Usenet job"
                );
            }
            Err(err) => {
                tracing::warn!(
                    instance = %self.cfg.id,
                    info_hash = %job.info.info_hash,
                    error = %err,
                    "failed to verify Usenet job before save_held"
                );
            }
        }
    }

    async fn confirm_job_revision(
        &self,
        job: &Job,
        check_db_checkpoint: bool,
    ) -> Result<RevisionStatus> {
        use monarr_db::rusqlite::{params, OptionalExtension};
        use sha2::{Digest, Sha256};

        let instance = self.cfg.id.clone();
        let hash = job.info.info_hash.to_ascii_lowercase();
        let generation = job.info.added_at.to_rfc3339();
        let expected_route = self.route_digest();
        let grants = JobGrantSnapshot::capture(job)?;
        let expected_submission_category = job
            .submitted_category
            .as_deref()
            .or(job.info.category.as_deref())
            .map(str::to_owned);
        let marker = job.marker.clone();
        let remote_id = job.remote_id.clone();
        let processing_claimed = grants.processing_claimed;
        let processing_failure = job
            .processing
            .as_ref()
            .and_then(|p| p.failure())
            .map(serde_json::to_string)
            .transpose()
            .map_err(|_| MonarrError::Database("encode processing proof".into()))?;

        self.db
            .with_conn(move |conn| {
                let err = |_: monarr_db::rusqlite::Error| {
                    MonarrError::Database("verify Usenet job revision".into())
                };
                let job_row: Option<(i64, Option<String>, bool, Option<String>)> = conn
                    .query_row(
                        "SELECT removed, generation, manifest IS NOT NULL, checkpoint
                         FROM usenet_jobs
                         WHERE info_hash=?1 AND instance_id=?2",
                        params![hash, instance],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                    )
                    .optional()
                    .map_err(err)?;
                let Some((removed, db_generation, has_manifest, raw_checkpoint)) = job_row else {
                    return Ok(RevisionStatus::StaleGeneration);
                };
                if removed != 0
                    || has_manifest
                    || db_generation.as_deref() != Some(generation.as_str())
                {
                    return Ok(RevisionStatus::StaleGeneration);
                }
                if grants
                    .route_digest
                    .as_ref()
                    .is_some_and(|digest| digest != &expected_route)
                {
                    return Ok(RevisionStatus::Changed(
                        "external queue route changed, inspect the original job",
                    ));
                }
                if check_db_checkpoint {
                    let Some(raw) = raw_checkpoint else {
                        return Ok(RevisionStatus::StaleGeneration);
                    };
                    let checkpoint: Value = serde_json::from_str(&raw).map_err(|_| {
                        MonarrError::Database("invalid external Usenet checkpoint".into())
                    })?;
                    if let Some(reason) = grants.mismatch_reason(&checkpoint, &expected_route) {
                        return Ok(RevisionStatus::Changed(reason));
                    }
                }

                type UsenetSubmissionRow = (
                    Option<String>,
                    Option<String>,
                    String,
                    Option<String>,
                    Option<String>,
                );
                let sub_row: Option<UsenetSubmissionRow> = conn
                    .query_row(
                        "SELECT binding_id, category, state, marker, remote_id
                         FROM external_usenet_submissions
                         WHERE instance_id=?1 AND info_hash=?2 AND generation=?3",
                        params![instance, hash, generation],
                        |row| {
                            Ok((
                                row.get(0)?,
                                row.get(1)?,
                                row.get(2)?,
                                row.get(3)?,
                                row.get(4)?,
                            ))
                        },
                    )
                    .optional()
                    .map_err(err)?;
                let Some((sub_binding_id, sub_category, sub_state, sub_marker, sub_remote_id)) =
                    sub_row
                else {
                    return Ok(RevisionStatus::Changed(
                        "external submission receipt missing",
                    ));
                };
                if sub_state == "rejected" || sub_marker.as_deref() != Some(marker.as_str()) {
                    return Ok(RevisionStatus::Changed(
                        "external submission receipt changed",
                    ));
                }
                if sub_category != expected_submission_category {
                    return Ok(RevisionStatus::Changed(
                        "external submission category changed",
                    ));
                }
                if sub_remote_id.is_some() && remote_id.is_some() && sub_remote_id != remote_id {
                    return Ok(RevisionStatus::Changed(
                        "external submission remote ID changed",
                    ));
                }

                let mut stmt = conn
                    .prepare_cached(
                        "SELECT id, catalog_item_id, node_ids_json, state, blocklisted
                         FROM transfer_bindings
                         WHERE info_hash=?1",
                    )
                    .map_err(err)?;
                let bindings = stmt
                    .query_map([&hash], |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                            row.get::<_, String>(3)?,
                            row.get::<_, bool>(4)?,
                        ))
                    })
                    .map_err(err)?
                    .collect::<std::result::Result<Vec<_>, _>>()
                    .map_err(err)?;
                if bindings.len() > 1 {
                    return Ok(RevisionStatus::Changed(
                        "ambiguous transfer binding for Usenet job",
                    ));
                }
                let binding = bindings.into_iter().next();
                if let Some((id, _, _, state, blocklisted)) = &binding {
                    if *blocklisted || state == "failed" {
                        return Ok(RevisionStatus::Changed(
                            "transfer binding blocklisted or failed",
                        ));
                    }
                    if sub_binding_id.as_deref() != Some(id.as_str()) {
                        return Ok(RevisionStatus::Changed(
                            "external submission binding changed",
                        ));
                    }
                } else if sub_binding_id.is_some() {
                    return Ok(RevisionStatus::Changed("transfer binding withdrawn"));
                }

                if processing_claimed {
                    let other_exists: bool = conn
                        .query_row(
                            "SELECT EXISTS(
                                SELECT 1 FROM external_usenet_submissions other
                                WHERE other.instance_id=?1
                                  AND (other.info_hash=?2
                                       OR (other.remote_id IS NOT NULL AND other.remote_id=?3))
                                  AND (other.info_hash<>?2 OR other.generation<>?4)
                            )",
                            params![instance, hash, remote_id, generation],
                            |row| row.get(0),
                        )
                        .map_err(err)?;
                    if binding.is_some()
                        || sub_binding_id.is_some()
                        || sub_state != "accepted"
                        || other_exists
                    {
                        return Ok(RevisionStatus::Changed("processing retry grant withdrawn"));
                    }
                }

                let mut digest = Sha256::new();
                let push_opt = |digest: &mut Sha256, value: Option<&str>| match value {
                    Some(v) => {
                        digest.update([1u8]);
                        digest.update((v.len() as u64).to_be_bytes());
                        digest.update(v.as_bytes());
                    }
                    None => digest.update([0u8]),
                };
                push_opt(&mut digest, Some(&expected_route));
                push_opt(&mut digest, grants.category.as_deref());
                push_opt(&mut digest, grants.submitted_category.as_deref());
                push_opt(&mut digest, sub_category.as_deref());
                push_opt(&mut digest, sub_binding_id.as_deref());
                if let Some((id, item_id, nodes_json, _, _)) = &binding {
                    digest.update([1u8]);
                    push_opt(&mut digest, Some(id));
                    push_opt(&mut digest, Some(item_id));
                    push_opt(&mut digest, Some(nodes_json));
                } else {
                    digest.update([0u8]);
                }
                digest.update([u8::from(processing_claimed)]);
                push_opt(&mut digest, processing_failure.as_deref());
                Ok(RevisionStatus::Valid(hex::encode(digest.finalize())))
            })
            .await
    }

    pub fn new(cfg: UsenetQueueConfig, db: Database) -> Result<Self> {
        let invalid =
            || MonarrError::Config("invalid external Usenet instance, endpoint or mount".into());
        if !cfg.enabled
            || cfg.id.is_empty()
            || cfg.id.eq_ignore_ascii_case("usenet")
            || !cfg
                .id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-._".contains(&b))
            || !files::clean(&cfg.remote_root)
            || !files::clean(&cfg.local_root)
            || cfg.local_root.parent().is_none()
            || cfg.url.chars().any(char::is_control)
        {
            return Err(invalid());
        }
        let mut endpoint =
            validate_http_url_with_policy(&cfg.url, IpScopePolicy::AllowPrivateButBlockMetadata)
                .map_err(|_| invalid())?;
        if !endpoint.username().is_empty()
            || endpoint.password().is_some()
            || endpoint.query().is_some()
            || endpoint.fragment().is_some()
        {
            return Err(invalid());
        }
        let suffix = match cfg.driver {
            UsenetQueueDriver::Sabnzbd => "/api",
            UsenetQueueDriver::Nzbget => "/jsonrpc",
        };
        let mut path = endpoint.path().trim_end_matches('/').to_string();
        if !path.ends_with(suffix) {
            path.push_str(suffix);
        }
        endpoint.set_path(&path);
        let backend = Self {
            cfg,
            db,
            endpoint,
            http: HttpClientPool::try_shared()?.no_redirect_private().clone(),
            auth_blocked: AtomicBool::new(false),
            reads_verified: AtomicBool::new(false),
            retry_until: Default::default(),
            operations: Mutex::new(()),
            events: Default::default(),
        };
        let secret = backend.secret().trim();
        if secret.is_empty()
            || secret.starts_with("${")
            || secret == "[REDACTED]"
            || (backend.cfg.driver == UsenetQueueDriver::Nzbget
                && backend
                    .cfg
                    .username
                    .as_deref()
                    .is_none_or(|s| s.trim().is_empty() || s.contains(':')))
        {
            return Err(MonarrError::Config(
                "missing or unresolved Usenet queue credentials".into(),
            ));
        }
        Ok(backend)
    }

    fn secret(&self) -> &str {
        match self.cfg.driver {
            UsenetQueueDriver::Sabnzbd => &self.cfg.api_key,
            UsenetQueueDriver::Nzbget => &self.cfg.password,
        }
        .as_ref()
        .map_or("", |s| s.expose_secret())
    }

    fn require_write(&self) -> Result<()> {
        if self.cfg.read_only {
            return Err(MonarrError::Policy("Usenet queue is read-only".into()));
        }
        if self.auth_blocked.load(Ordering::Acquire) {
            return Err(MonarrError::Policy(
                "Usenet queue authentication suspended".into(),
            ));
        }
        Ok(())
    }

    // The caller holds operations through preflight and any following add.
    async fn probe_access(&self) -> Result<()> {
        self.reads_verified.store(false, Ordering::Release);
        self.version().await?;
        self.observations(&[]).await?;
        self.reads_verified.store(true, Ordering::Release);
        Ok(())
    }

    fn allowed_category(&self, name: &str) -> bool {
        !name.chars().any(char::is_control)
            && (self.cfg.categories.is_empty() || self.cfg.categories.iter().any(|v| v == name))
    }

    fn route_digest(&self) -> String {
        use sha2::{Digest, Sha256};
        let mut input = Sha256::new();
        for value in [
            self.endpoint.as_str().as_bytes(),
            self.cfg.remote_root.as_os_str().as_encoded_bytes(),
            self.cfg.local_root.as_os_str().as_encoded_bytes(),
        ] {
            input.update((value.len() as u64).to_be_bytes());
            input.update(value);
        }
        hex::encode(input.finalize())
    }

    async fn capture_mount(&self) -> Result<monarr_core::QueueMount> {
        let root = self.cfg.local_root.clone();
        tokio::task::spawn_blocking(move || monarr_core::QueueMount::capture(&root))
            .await
            .map_err(|_| MonarrError::Storage("external mount check interrupted".into()))?
    }

    fn owned_checkpoint(&self, row: Value) -> Option<Job> {
        let job: Job = match serde_json::from_value(row) {
            Ok(job) => job,
            Err(err) => {
                tracing::warn!(
                    instance = %self.cfg.id,
                    error = %err,
                    "ignoring corrupt external Usenet checkpoint"
                );
                return None;
            }
        };
        if job.driver != self.cfg.driver
            || job.info.instance_id != self.cfg.id
            || job.info.backend != TransferBackendKind::Usenet
        {
            tracing::warn!(
                instance = %self.cfg.id,
                info_hash = %job.info.info_hash,
                "refusing Usenet job with mismatched queue ownership"
            );
            return None;
        }
        Some(job)
    }

    async fn jobs(&self) -> Result<Vec<Job>> {
        let expected_route = self.route_digest();
        let mut jobs = Vec::new();
        for row in self.db.usenet_checkpoints(&self.cfg.id).await? {
            let Some(job) = self.owned_checkpoint(row) else {
                continue;
            };
            if job
                .route_digest
                .as_ref()
                .is_some_and(|digest| digest != &expected_route)
            {
                tracing::warn!(
                    instance = %self.cfg.id,
                    info_hash = %job.info.info_hash,
                    "refusing Usenet job with changed queue route"
                );
                continue;
            }
            jobs.push(job);
        }
        Ok(jobs)
    }

    async fn save(&self, job: &Job) -> Result<()> {
        self.db.save_usenet_job(&job.info, &job.checkpoint()?).await
    }

    async fn output_inventory(&self, job: &Job, row: &Observation) -> Result<files::Inventory> {
        let root = self.cfg.local_root.clone();
        if self.cfg.verified_handoff || job.native_hash.is_some() {
            // Never downgrade an existing native submission to directory scanning.
            let Some(hash) = job
                .native_hash
                .clone()
                .filter(|_| self.cfg.verified_handoff && row.destination.is_none())
            else {
                return Err(MonarrError::Storage(
                    "inconsistent native Usenet handoff mode".into(),
                ));
            };
            let unavailable = |_| MonarrError::Storage("verified Usenet output unavailable".into());
            let output = self
                .verified_output(&row.id, &job.marker, &hash)
                .await
                .map_err(unavailable)?;
            let previous = job.fingerprint.clone();
            let cancel = CancellationToken::new();
            let _guard = cancel.clone().drop_guard();
            let (inventory, output, hash) = tokio::task::spawn_blocking(move || {
                let result =
                    files::verified_inventory(&root, &hash, &output, previous.as_deref(), &cancel);
                result.map(|inventory| (inventory, output, hash))
            })
            .await
            .map_err(|_| MonarrError::Storage("Usenet verification interrupted".into()))??;
            // Only a stable observation hashes the files. That read can take
            // minutes. Recheck the producer's authority and exact declaration
            // before sealing an offline receipt. Never refresh it after commit.
            if job.fingerprint.as_ref() == Some(&inventory.fingerprint) {
                let fresh = self
                    .verified_output(&row.id, &job.marker, &hash)
                    .await
                    .map_err(unavailable)?;
                if fresh.version != output.version
                    || fresh.info_hash != output.info_hash
                    || fresh.generation != output.generation
                    || !fresh
                        .files
                        .iter()
                        .map(|f| (&f.path, f.size, &f.sha256))
                        .eq(output.files.iter().map(|f| (&f.path, f.size, &f.sha256)))
                {
                    return Err(MonarrError::Storage(
                        "verified Usenet output changed during verification".into(),
                    ));
                }
            }
            return Ok(inventory);
        }
        let destination = row.destination.as_deref().ok_or_else(|| {
            MonarrError::Storage("external history has no final destination".into())
        })?;
        let mapped =
            files::mapped(Path::new(destination), &self.cfg.remote_root, &root).map_err(|_| {
                MonarrError::Storage("external history path outside configured mount".into())
            })?;
        let marker = job.marker.clone();
        let previous = job.fingerprint.clone();
        let cancel = CancellationToken::new();
        let _guard = cancel.clone().drop_guard();
        tokio::task::spawn_blocking(move || {
            files::local_inventory(&root, mapped, &marker, previous.as_deref(), || {
                cancel.is_cancelled()
            })
        })
        .await
        .map_err(|_| MonarrError::Storage("Usenet inventory interrupted".into()))?
    }

    async fn observe(&self, job: &mut Job, row: &Observation) -> Option<files::Inventory> {
        if !job.check_processing(row) {
            job.hold("processing retry unconfirmed, inspect the original job");
            return None;
        }
        if let Some(pending) = job.pending_category.take() {
            debug_assert_eq!(pending, row.category);
            job.info.category = Some(pending);
        }
        job.remote_id = Some(row.id.clone());
        job.info.client_state = Some(row.status.clone());
        job.info.error_message = None;
        if let Some(progress) = row.progress {
            job.info.progress = progress.min(0.999);
            job.info.downloaded_bytes = (job.info.total_bytes as f64 * job.info.progress) as u64;
        }
        if row.state != TransferState::Completed {
            job.fingerprint = None;
            job.observation_revision = None;
            job.info.state = row.state;
            if row.state == TransferState::Error {
                job.info.client_state = Some("failed".into());
                job.info.error_message = Some(
                    row.reason
                        .unwrap_or("external client reported failure")
                        .into(),
                );
            } else if row.status == "warning" {
                job.info.error_message = row.reason.map(str::to_owned);
            }
            return None;
        }
        if !job.permits_output(row, &self.cfg.remote_root) {
            job.hold("external single-file grant changed, restore the original destination");
            return None;
        }
        let Ok(current) = self.capture_mount().await else {
            job.hold("external completion mount unavailable");
            return None;
        };
        if job.mount.as_ref().is_some_and(|old| old != &current) {
            job.hold("external completion mount changed, restore the authorized directory");
            return None;
        }
        job.mount = Some(current);
        let inventory = match self.output_inventory(job, row).await {
            Ok(inv) => inv,
            Err(MonarrError::Storage(msg)) => {
                job.hold(&msg);
                return None;
            }
            Err(_) => {
                job.hold("external output missing or unreadable, check the mount");
                return None;
            }
        };
        // The downloader can report completion just before a remote mount settles.
        // Require identical identities, lengths and mtimes on consecutive observations.
        if job.fingerprint.as_ref() != Some(&inventory.fingerprint) {
            job.info.state = TransferState::Checking;
            job.info.client_state = Some("confirming_output".into());
            job.fingerprint = Some(inventory.fingerprint);
            return None;
        }
        if job.native_hash.is_none() && inventory.local_content_sha256.is_none() {
            job.hold("external output verification incomplete");
            return None;
        }
        if self.capture_mount().await.ok() != job.mount {
            job.hold("external completion mount changed during verification");
            return None;
        }
        Some(inventory)
    }

    async fn publish_inventory(
        &self,
        mut job: Job,
        inventory: files::Inventory,
    ) -> Result<TransferDeltaCompletion> {
        // An ordinary local baseline cannot authorize a peer handoff.
        job.local_content_sha256 = inventory.local_content_sha256;
        job.info.state = TransferState::Completed;
        job.info.completed_at = Some(Utc::now());
        job.info.progress = 1.0;
        job.info.downloaded_bytes = job.info.total_bytes;
        job.info.files = inventory.files;
        job.info.save_path = inventory.directory;
        self.db
            .save_usenet_observation(&job.info, &job.checkpoint()?, Some(inventory.observed))
            .await?;
        Ok(TransferDeltaCompletion {
            info_hash: job.info.info_hash,
            name: job.info.name,
            backend: self.kind(),
            save_path: job.info.files[0].path.clone(),
        })
    }

    /// Ordinary clients can discard or reassign history during a long hash.
    /// Recheck only jobs about to publish, in bounded groups. A mismatched
    /// item invalidates its own observation without hiding valid siblings.
    async fn confirm_ordinary(
        &self,
        pending: &mut Vec<(Job, &Observation, files::Inventory)>,
        completed: &mut Vec<TransferDeltaCompletion>,
    ) -> Result<()> {
        if pending.is_empty() {
            return Ok(());
        }
        let ids = pending.iter().map(|(_, row, _)| row.id.as_str()).collect();
        let rows = self.observations_for_ids(ids).await;
        for (mut job, before, inventory) in pending.drain(..) {
            let current = rows
                .as_ref()
                .ok()
                .and_then(|rows| Observation::unique(rows, &job));
            if !current.is_some_and(|after| {
                after.in_history
                    && after.state == TransferState::Completed
                    && self.allowed_category(&after.category)
                    && after.category == before.category
                    && job.permits_output(after, &self.cfg.remote_root)
                    && after.status == before.status
                    && after.destination == before.destination
                    && after.processing == before.processing
                    && job.check_processing(after)
            }) {
                job.hold("external ownership or completion changed during verification");
                self.save_held(&job).await;
                continue;
            }
            match self.confirm_job_revision(&job, true).await {
                Ok(RevisionStatus::Valid(rev))
                    if job.observation_revision.as_ref() == Some(&rev) => {}
                Ok(RevisionStatus::StaleGeneration) => continue,
                Ok(RevisionStatus::Changed(reason)) => {
                    job.hold(reason);
                    self.save_held(&job).await;
                    continue;
                }
                Ok(RevisionStatus::Valid(_)) => {
                    job.hold(
                        "external ownership, category, route, binding, or processing grant changed",
                    );
                    self.save_held(&job).await;
                    continue;
                }
                Err(err) => {
                    job.hold("external ownership verification failed");
                    self.save_held(&job).await;
                    return Err(err);
                }
            }
            // Other members of the batch also took time to hash. Check for
            // late files at the original scope immediately before publication.
            let root = self.cfg.local_root.clone();
            let remote = self.cfg.remote_root.clone();
            let marker = job.marker.clone();
            let destination = before.destination.clone();
            let mount = job.mount.clone();
            let directory = inventory.directory.clone();
            let fingerprint = inventory.fingerprint.clone();
            let stable = tokio::task::spawn_blocking(move || {
                mount?.verify(&directory).ok()?;
                let target = Path::new(destination.as_deref()?);
                let mapped = files::mapped(target, &remote, &root).ok()?;
                Some(files::inventory(&root, mapped, &marker).ok()?.fingerprint == fingerprint)
            })
            .await;
            if !matches!(stable, Ok(Some(true))) {
                job.hold("external output changed before publication");
                self.save_held(&job).await;
                continue;
            }
            completed.push(self.publish_inventory(job, inventory).await?);
        }
        // Preserve the existing authentication and rate-limit backoff.
        rows.map(|_| ())
    }

    /// One poller per configured external instance. A credential failure stays
    /// suspended until configuration reload, even if other modules query health.
    pub async fn run(&self, events: EventBus, cancel: CancellationToken) {
        let _ = self.events.set(events.clone());
        let base = self.cfg.poll_interval_secs.clamp(2, 3600);
        let mut delay = base;
        loop {
            let result = tokio::select! {
                biased;
                _ = cancel.cancelled() => break,
                result = self.poll_delta_completions() => result,
            };
            match result {
                Ok(completions) => {
                    delay = base;
                    for job in completions {
                        events.publish(MonarrEvent::TransferCompleted {
                            info_hash: job.info_hash,
                            name: job.name,
                            backend: job.backend,
                            save_path: job.save_path,
                            at: Utc::now(),
                        });
                    }
                }
                Err(err) => {
                    tracing::warn!(instance = %self.cfg.id, error = %err, "Usenet queue poll failed");
                    if self.auth_blocked.load(Ordering::Acquire) {
                        cancel.cancelled().await;
                        break;
                    }
                    delay = (delay * 2).min(300).max(base);
                    if let MonarrError::RateLimited { retry_after_ms } = err {
                        delay = delay.max(retry_after_ms.div_ceil(1000));
                    }
                }
            }
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = tokio::time::sleep(Duration::from_secs(delay)) => {}
            }
        }
    }
}

#[async_trait]
impl TransferBackend for UsenetQueueBackend {
    fn kind(&self) -> TransferBackendKind {
        TransferBackendKind::Usenet
    }

    fn name(&self) -> &str {
        &self.cfg.id
    }

    fn translate_remote_to_local(&self, path: &Path) -> Result<PathBuf> {
        // Stored manifests already use local paths.
        if files::clean(path) && path.starts_with(&self.cfg.local_root) {
            Ok(path.to_path_buf())
        } else {
            files::mapped(path, &self.cfg.remote_root, &self.cfg.local_root)
        }
    }

    fn translate_local_to_remote(&self, path: &Path) -> Result<PathBuf> {
        files::mapped(path, &self.cfg.local_root, &self.cfg.remote_root)
    }

    async fn health_check(&self) -> Result<()> {
        let _guard = self.operations.lock().await;
        self.probe_access().await
    }

    async fn client_version(&self) -> Option<ClientVersionInfo> {
        let _guard = self.operations.lock().await;
        let result = self.version().await;
        Some(ClientVersionInfo {
            backend: self.kind(),
            instance_id: self.cfg.id.clone(),
            client_name: match self.cfg.driver {
                UsenetQueueDriver::Sabnzbd => "SABnzbd",
                UsenetQueueDriver::Nzbget => "NZBGet",
            }
            .into(),
            read_only: self.cfg.read_only,
            reachable: result.is_ok(),
            error: result.as_ref().err().map(ToString::to_string),
            app_version: result.unwrap_or_else(|_| "unknown".into()),
            api_version: None,
            engine_version: None,
        })
    }

    async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
        Ok(self.jobs().await?.into_iter().map(|j| j.info).collect())
    }

    async fn get_transfer(&self, hash: &str) -> Result<Option<TransferInfo>> {
        Ok(self
            .jobs()
            .await?
            .into_iter()
            .find(|j| j.info.info_hash.eq_ignore_ascii_case(hash))
            .map(|j| j.info))
    }

    async fn add_transfer(&self, req: AddTransferRequest) -> Result<TransferInfo> {
        self.require_write()?;
        if req.save_path.is_some() {
            return Err(MonarrError::Policy(
                "external Usenet destinations are controlled by category".into(),
            ));
        }
        let TransferSource::NzbBytes(raw) = req.source else {
            return Err(MonarrError::Policy(
                "external Usenet requires NZB bytes".into(),
            ));
        };
        let category = req
            .category
            .or_else(|| match self.cfg.categories.as_slice() {
                [one] => Some(one.clone()),
                _ => None,
            });
        if !self.allowed_category(category.as_deref().unwrap_or_default()) {
            return Err(MonarrError::Policy("Usenet category is not allowed".into()));
        }
        let doc = monarr_usenet::validate_nzb_bytes(&raw)?;
        let hash = usenet_job_id(&self.cfg.id, &raw);
        let mut token = [0u8; 16];
        SystemRandom::new()
            .fill(&mut token)
            .map_err(|_| MonarrError::Internal("generate submission token".into()))?;
        let mut job = Job {
            info: TransferInfo {
                id: hash.clone(),
                info_hash: hash.clone(),
                name: monarr_core::redact_embedded_urls(&doc.files[0].subject),
                backend: self.kind(),
                instance_id: self.cfg.id.clone(),
                state: TransferState::Checking,
                client_state: Some("submission_unknown".into()),
                category,
                tags: req.tags,
                save_path: self.cfg.local_root.clone(),
                total_bytes: doc.total_bytes,
                added_at: Utc::now(),
                ..Default::default()
            },
            driver: self.cfg.driver,
            marker: format!("monarr_{}", hex::encode(token)),
            native_hash: self
                .cfg
                .verified_handoff
                .then(|| usenet_job_id("usenet", &raw)),
            nzb_sha256: Some(hex::encode(ring::digest::digest(
                &ring::digest::SHA256,
                &raw,
            ))),
            local_content_sha256: None,
            single_output_sha256: None,
            submitted_category: None,
            pending_category: None,
            processing: (self.cfg.driver == UsenetQueueDriver::Nzbget
                && !self.cfg.verified_handoff)
                .then(|| processing::Processing::new(&doc)),
            route_digest: Some(self.route_digest()),
            mount: match self.capture_mount().await {
                Ok(root) => Some(root),
                Err(MonarrError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => return Err(e),
            },
            remote_id: None,
            fingerprint: None,
            observation_revision: None,
        };
        let _guard = self.operations.lock().await;
        self.require_write()?;
        if let Some(existing) = self
            .jobs()
            .await?
            .into_iter()
            .find(|j| j.info.info_hash == hash)
        {
            if existing.info.category != job.info.category
                || (existing.nzb_sha256.is_some() && existing.nzb_sha256 != job.nzb_sha256)
                || existing.native_hash != job.native_hash
                || existing.pending_category.is_some()
                || existing.remote_id.is_none()
                || existing.info.state == TransferState::Error
                || matches!(
                    existing.info.client_state.as_deref(),
                    None | Some(
                        "submission_unknown"
                            | "submission_sending"
                            | "awaiting_confirmation"
                            | "warning"
                            | "confirming_output"
                    )
                )
                || !self
                    .db
                    .owns_external_usenet_replay(
                        &existing.info,
                        req.usenet_binding_id,
                        &existing.checkpoint()?,
                    )
                    .await?
            {
                return Err(MonarrError::Policy(
                    "existing failed, conflicting or unconfirmed Usenet submission".into(),
                ));
            }
            return Ok(existing.info);
        }
        // A version response alone may be public. Never discover an add-only
        // key after the server has already accepted a payload we cannot track.
        if !self.reads_verified.load(Ordering::Acquire) {
            self.probe_access().await?;
        } else {
            self.check_throttle().await?;
        }
        job.info.client_state = Some("submission_sending".into());
        if !self
            .db
            .reserve_usenet_submission(&job.info, &job.checkpoint()?, req.usenet_binding_id)
            .await?
        {
            return Err(MonarrError::Policy("Usenet job identity conflict".into()));
        }
        // An interrupted response may still mean acceptance. Retain the marker,
        // never send a second copy, and reconcile against both queue and history.
        let id = match self.submit(&job, raw, req.paused).await {
            Ok(Some(id)) => id,
            Ok(None) => {
                self.db
                    .reject_usenet_submission(&job.info, &job.marker)
                    .await?;
                return Err(MonarrError::Policy(
                    "External Usenet client rejected the NZB submission".into(),
                ));
            }
            Err(err)
                if self.auth_blocked.load(Ordering::Acquire)
                    && matches!(err, MonarrError::Policy(_)) =>
            {
                self.db
                    .reject_unauthorized_usenet_submission(&job.info, &job.marker)
                    .await?;
                return Err(err);
            }
            Err(err) => {
                job.hold("submission outcome unknown, inspect queue and history");
                self.save(&job).await?;
                return Err(err);
            }
        };
        job.remote_id = Some(id);
        job.info.state = if req.paused {
            TransferState::Paused
        } else {
            TransferState::Queued
        };
        job.info.client_state = Some(if req.paused { "paused" } else { "queued" }.into());
        self.save(&job).await?;
        Ok(job.info)
    }

    fn validate_removal(&self, _: &TransferInfo) -> Result<()> {
        Err(MonarrError::Policy(
            "external Usenet removal cannot guarantee file preservation".into(),
        ))
    }

    async fn control_transfer(
        &self,
        hash: &str,
        action: TransferAction,
        _: DeletePolicy,
    ) -> Result<()> {
        self.require_write()?;
        if !matches!(action, TransferAction::Pause | TransferAction::Resume) {
            return Err(MonarrError::Policy(
                "unsupported external Usenet control".into(),
            ));
        }
        let _guard = self.operations.lock().await;
        let mut job = self
            .jobs()
            .await?
            .into_iter()
            .find(|j| j.info.info_hash.eq_ignore_ascii_case(hash))
            .ok_or_else(|| MonarrError::NotFound("Usenet job not found".into()))?;
        if job.terminal()
            || job.processing_claimed()
            || job.pending_category.is_some()
            || job.remote_id.is_none()
            || !self.allowed_category(job.info.category.as_deref().unwrap_or_default())
        {
            return Err(MonarrError::Policy(
                "Usenet job cannot be controlled".into(),
            ));
        }
        if self
            .db
            .external_usenet_requires_generation(&job.info)
            .await?
        {
            return Err(MonarrError::Policy(
                "reused Usenet job requires instance, generation and remote ID".into(),
            ));
        }
        let confirmed = |row: &Observation| {
            if action == TransferAction::Pause {
                row.state == TransferState::Paused
            } else {
                matches!(
                    row.state,
                    TransferState::Queued | TransferState::Downloading
                )
            }
        };
        let rows = self.observations(std::slice::from_ref(&job)).await?;
        let row = Observation::unique(&rows, &job)
            .filter(|r| !r.in_history && r.state != TransferState::Checking)
            .ok_or_else(|| MonarrError::Policy("absent or ambiguous Usenet queue owner".into()))?;
        if confirmed(row) {
            self.observe(&mut job, row).await;
            return self.save(&job).await;
        }
        // Read back even when the edit reply was lost. Never repeat the edit
        // or claim its effect from a transport acknowledgement.
        let result = self.toggle(&row.id, action).await;
        let fresh = self.observations(std::slice::from_ref(&job)).await;
        let Some(after) = fresh
            .as_ref()
            .ok()
            .and_then(|rows| Observation::unique(rows, &job))
            .filter(|r| !r.in_history && confirmed(r))
        else {
            job.hold("queue control unconfirmed, check current state");
            self.save(&job).await?;
            result?;
            fresh?;
            return Err(MonarrError::Policy(
                "Usenet control was not confirmed".into(),
            ));
        };
        self.observe(&mut job, after).await;
        self.save(&job).await
    }

    async fn poll_delta_completions(&self) -> Result<Vec<TransferDeltaCompletion>> {
        let _guard = self.operations.lock().await;
        let expected_route = self.route_digest();
        let mut jobs = Vec::new();
        for row in self.db.usenet_checkpoints(&self.cfg.id).await? {
            let Some(mut job) = self.owned_checkpoint(row) else {
                continue;
            };
            if job.terminal() {
                continue;
            }
            if job
                .route_digest
                .as_ref()
                .is_some_and(|digest| digest != &expected_route)
            {
                job.hold("external queue route changed, inspect the original job");
                self.save_held(&job).await;
                continue;
            }
            jobs.push(job);
        }
        if jobs.is_empty() {
            return Ok(Vec::new());
        }
        let rows = self.observations(&jobs).await?;
        let mut completed = Vec::new();
        let mut pending = Vec::new();
        for mut job in jobs {
            if job.native_hash.is_none() {
                match self.confirm_job_revision(&job, true).await {
                    Ok(RevisionStatus::StaleGeneration) => continue,
                    Ok(RevisionStatus::Changed(reason)) => {
                        job.hold(reason);
                        self.save_held(&job).await;
                        continue;
                    }
                    Ok(RevisionStatus::Valid(rev)) => {
                        if job.fingerprint.is_some()
                            && job.observation_revision.as_ref() != Some(&rev)
                        {
                            job.hold("external ownership, category, route, binding, or processing grant changed");
                            self.save_held(&job).await;
                            continue;
                        }
                    }
                    Err(err) => {
                        tracing::warn!(
                            instance = %self.cfg.id,
                            info_hash = %job.info.info_hash,
                            error = %err,
                            "failed to verify Usenet job revision"
                        );
                        job.hold("external ownership verification failed");
                        self.save_held(&job).await;
                        continue;
                    }
                }
            }
            match Observation::unique(&rows, &job) {
                Some(row)
                    if self.allowed_category(&row.category)
                        && self
                            .allowed_category(job.info.category.as_deref().unwrap_or_default()) =>
                {
                    if let Some(inventory) = self.observe(&mut job, row).await {
                        if job.native_hash.is_some() {
                            // The peer proof was already refreshed after hashing.
                            completed.push(self.publish_inventory(job, inventory).await?);
                        } else {
                            pending.push((job, row, inventory));
                            if pending.len() == protocol::CONFIRM_BATCH {
                                self.confirm_ordinary(&mut pending, &mut completed).await?;
                            }
                        }
                        continue;
                    }
                    if job.native_hash.is_none() && job.fingerprint.is_some() {
                        match self.confirm_job_revision(&job, false).await {
                            Ok(RevisionStatus::StaleGeneration) => continue,
                            Ok(RevisionStatus::Changed(reason)) => {
                                job.hold(reason);
                                self.save_held(&job).await;
                                continue;
                            }
                            Ok(RevisionStatus::Valid(rev)) => job.observation_revision = Some(rev),
                            Err(err) => {
                                tracing::warn!(
                                    instance = %self.cfg.id,
                                    info_hash = %job.info.info_hash,
                                    error = %err,
                                    "failed to stage Usenet job revision"
                                );
                                job.hold("external ownership verification failed");
                                self.save_held(&job).await;
                                continue;
                            }
                        }
                    }
                }
                _ => {
                    job.hold(
                        "missing or ambiguous queue history, check identity and post-processing",
                    );
                }
            };
            self.save(&job).await?;
            if job.info.state == TransferState::Error {
                if let Some(events) = self.events.get() {
                    events.publish(monarr_usenet::terminal_failure_event(&job.info));
                }
            }
        }
        self.confirm_ordinary(&mut pending, &mut completed).await?;
        Ok(completed)
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod regression_tests {
    use super::*;
    use serde_json::json;

    fn test_backend(dir: &Path) -> UsenetQueueBackend {
        let db = Database::open(&dir.join("test.db")).unwrap();
        let cfg = UsenetQueueConfig {
            enabled: true,
            read_only: false,
            driver: UsenetQueueDriver::Nzbget,
            id: "queue-a".into(),
            url: "http://127.0.0.1:8080/client/".into(),
            username: Some("user".into()),
            password: Some("superSecret".into()),
            api_key: Some("superSecret".into()),
            remote_root: "/remote".into(),
            local_root: dir.join("completed"),
            categories: vec!["tv".into()],
            ..Default::default()
        };
        UsenetQueueBackend::new(cfg, db).unwrap()
    }

    fn test_job(backend: &UsenetQueueBackend, claimed: bool, history_time: i64) -> Job {
        let processing: processing::Processing = serde_json::from_value(json!({
            "files": 1,
            "articles": 1,
            "failure": {
                "files": 1,
                "articles": 1,
                "bytes": 6,
                "directory": "dirhash",
                "history_time": history_time,
            },
            "claimed": claimed,
        }))
        .unwrap();
        Job {
            info: TransferInfo {
                id: "hash-a".into(),
                info_hash: "hash-a".into(),
                name: "Show.S01".into(),
                backend: TransferBackendKind::Usenet,
                instance_id: backend.cfg.id.clone(),
                state: TransferState::Checking,
                client_state: Some("awaiting_confirmation".into()),
                category: Some("tv".into()),
                save_path: backend.cfg.local_root.clone(),
                total_bytes: 6,
                added_at: Utc::now(),
                ..Default::default()
            },
            driver: UsenetQueueDriver::Nzbget,
            marker: "monarr_marker".into(),
            native_hash: None,
            nzb_sha256: Some("nzbsha".into()),
            local_content_sha256: None,
            single_output_sha256: None,
            route_digest: Some(backend.route_digest()),
            mount: None,
            submitted_category: None,
            pending_category: None,
            processing: Some(processing),
            remote_id: Some("91".into()),
            fingerprint: Some("fp-1".into()),
            observation_revision: None,
        }
    }

    #[tokio::test]
    async fn confirm_job_revision_detects_processing_failure_proof_mismatch() {
        let dir = tempfile::tempdir().unwrap();
        let backend = test_backend(dir.path());
        let job = test_job(&backend, true, 1780000000);
        assert!(backend
            .db
            .reserve_usenet_submission(&job.info, &job.checkpoint().unwrap(), None)
            .await
            .unwrap());
        backend.save(&job).await.unwrap();

        assert!(matches!(
            backend.confirm_job_revision(&job, true).await.unwrap(),
            RevisionStatus::Valid(_)
        ));

        backend
            .db
            .with_conn(|conn| {
                conn.execute(
                    "UPDATE usenet_jobs
                     SET checkpoint=json_set(checkpoint,'$.processing.failure.history_time',1780000999)
                     WHERE info_hash='hash-a'",
                    [],
                )
                .unwrap();
                Ok(())
            })
            .await
            .unwrap();

        assert!(matches!(
            backend.confirm_job_revision(&job, true).await.unwrap(),
            RevisionStatus::Changed(_)
        ));
    }

    #[tokio::test]
    async fn save_held_preserves_newer_checkpoint_and_stale_generation() {
        let dir = tempfile::tempdir().unwrap();
        let backend = test_backend(dir.path());
        let mut job = test_job(&backend, true, 1780000000);
        assert!(backend
            .db
            .reserve_usenet_submission(&job.info, &job.checkpoint().unwrap(), None)
            .await
            .unwrap());
        backend.save(&job).await.unwrap();

        // When DB checkpoint still matches in-memory grants, save_held persists the hold.
        let mut matching_hold = test_job(&backend, true, 1780000000);
        matching_hold.info.added_at = job.info.added_at;
        matching_hold.hold("external mismatch");
        backend.save_held(&matching_hold).await;
        let persisted = backend.jobs().await.unwrap().remove(0);
        assert_eq!(persisted.info.state, TransferState::Checking);
        assert!(persisted.fingerprint.is_none());

        // Withdraw processing.claimed in DB, then call save_held with stale in-memory grant.
        backend
            .db
            .with_conn(|conn| {
                conn.execute(
                    "UPDATE usenet_jobs
                     SET checkpoint=json_set(checkpoint,'$.processing.claimed',json('false'))
                     WHERE info_hash='hash-a'",
                    [],
                )
                .unwrap();
                Ok(())
            })
            .await
            .unwrap();

        job.hold("withdrawn grant");
        backend.save_held(&job).await;
        let after_withdraw = backend.jobs().await.unwrap().remove(0);
        assert!(!after_withdraw.processing_claimed());

        // Mark row removed (stale generation) and verify save_held does not resurrect it.
        backend
            .db
            .with_conn(|conn| {
                conn.execute(
                    "UPDATE usenet_jobs SET removed=1 WHERE info_hash='hash-a'",
                    [],
                )
                .unwrap();
                Ok(())
            })
            .await
            .unwrap();
        backend.save_held(&after_withdraw).await;
        assert!(backend.jobs().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn corrupt_or_unowned_checkpoint_is_refused_without_hiding_sibling() {
        let dir = tempfile::tempdir().unwrap();
        let backend = test_backend(dir.path());

        let mut sibling = test_job(&backend, false, 1780000000);
        sibling.info.id = "hash-sibling".into();
        sibling.info.info_hash = "hash-sibling".into();
        sibling.processing = None;
        assert!(backend
            .db
            .reserve_usenet_submission(&sibling.info, &sibling.checkpoint().unwrap(), None)
            .await
            .unwrap());
        backend.save(&sibling).await.unwrap();

        let mut wrong_driver = test_job(&backend, false, 1780000000);
        wrong_driver.info.id = "hash-driver".into();
        wrong_driver.info.info_hash = "hash-driver".into();
        wrong_driver.driver = UsenetQueueDriver::Sabnzbd;
        wrong_driver.processing = None;
        assert!(backend
            .db
            .reserve_usenet_submission(
                &wrong_driver.info,
                &wrong_driver.checkpoint().unwrap(),
                None
            )
            .await
            .unwrap());
        backend.save(&wrong_driver).await.unwrap();

        let mut rotated_route = test_job(&backend, false, 1780000000);
        rotated_route.info.id = "hash-route".into();
        rotated_route.info.info_hash = "hash-route".into();
        rotated_route.route_digest = Some("rotated-route".into());
        rotated_route.processing = None;
        assert!(backend
            .db
            .reserve_usenet_submission(
                &rotated_route.info,
                &rotated_route.checkpoint().unwrap(),
                None
            )
            .await
            .unwrap());
        backend.save(&rotated_route).await.unwrap();

        let mut corrupt = test_job(&backend, false, 1780000000);
        corrupt.info.id = "hash-corrupt".into();
        corrupt.info.info_hash = "hash-corrupt".into();
        corrupt.processing = None;
        assert!(backend
            .db
            .reserve_usenet_submission(&corrupt.info, &corrupt.checkpoint().unwrap(), None)
            .await
            .unwrap());
        backend.save(&corrupt).await.unwrap();
        backend
            .db
            .with_conn(|conn| {
                conn.execute(
                    "UPDATE usenet_jobs SET checkpoint='{not-json' WHERE info_hash='hash-corrupt'",
                    [],
                )
                .unwrap();
                Ok(())
            })
            .await
            .unwrap();

        let visible_jobs = backend.jobs().await.unwrap();
        assert_eq!(visible_jobs.len(), 1);
        assert_eq!(visible_jobs[0].info.info_hash, "hash-sibling");

        let listed = backend.list_transfers().await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].info_hash, "hash-sibling");

        assert!(backend
            .get_transfer("hash-sibling")
            .await
            .unwrap()
            .is_some());
        for refused in ["hash-corrupt", "hash-driver", "hash-route"] {
            assert!(backend.get_transfer(refused).await.unwrap().is_none());
            assert!(backend
                .control_transfer(refused, TransferAction::Pause, DeletePolicy::TorrentOnly)
                .await
                .is_err());
            assert!(backend.queue_job(refused, None).await.is_err());
        }
    }
}
