use crate::TransmissionBackend;
use monarr_core::{
    EventBus, MonarrError, MonarrEvent, Result, TransferBackend, TransferDeltaCompletion,
};
use monarr_db::Database;
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, RwLock as StdRwLock};
use tokio::sync::{Mutex as AsyncMutex, RwLock};
use tracing::warn;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TransmissionCheckpointEntry {
    pub info_hash: String,
    pub remote_id: String,
    pub session_id: String,
    pub added_date: i64,
    pub done_date: i64,
    pub was_complete: bool,
    pub completed_emitted: bool,
}

impl TransmissionCheckpointEntry {
    fn as_db_tuple(&self) -> (String, String, String, i64, i64, bool, bool) {
        (
            self.info_hash.clone(),
            self.remote_id.clone(),
            self.session_id.clone(),
            self.added_date,
            self.done_date,
            self.was_complete,
            self.completed_emitted,
        )
    }

    fn from_db_tuple(row: (String, String, String, i64, i64, bool, bool)) -> Self {
        Self {
            info_hash: row.0.to_ascii_lowercase(),
            remote_id: row.1,
            session_id: row.2,
            added_date: row.3,
            done_date: row.4,
            was_complete: row.5,
            completed_emitted: row.6,
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct TransmissionSyncState {
    pub initialized: bool,
    pub hydrated_from_db: bool,
    pub last_session_id: String,
    pub entries: HashMap<String, TransmissionCheckpointEntry>,
}

#[derive(Debug, Clone)]
pub(crate) struct TransmissionSyncRow {
    pub remote_id: String,
    pub info_hash: String,
    pub name: String,
    pub status: i64,
    pub error: i64,
    pub download_dir: String,
    pub left_until_done: u64,
    pub percent_done: f64,
    pub added_date: i64,
    pub done_date: i64,
    pub metadata_percent_complete: f64,
    pub have_unchecked: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawTorrentGetRow {
    #[serde(default)]
    id: serde_json::Value,
    hash_string: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    status: i64,
    #[serde(default)]
    error: i64,
    #[serde(default)]
    download_dir: String,
    #[serde(default)]
    left_until_done: u64,
    #[serde(default)]
    percent_done: f64,
    #[serde(default)]
    added_date: i64,
    #[serde(default)]
    done_date: i64,
    #[serde(default)]
    metadata_percent_complete: f64,
    #[serde(default)]
    have_unchecked: u64,
}

fn format_remote_id(v: &serde_json::Value) -> String {
    if let Some(n) = v.as_i64() {
        return n.to_string();
    }
    if let Some(n) = v.as_u64() {
        return n.to_string();
    }
    if let Some(s) = v.as_str() {
        return s.trim().to_string();
    }
    String::new()
}

fn has_forbidden_path_syntax(raw: &str) -> bool {
    raw.contains('\0')
        || Path::new(raw)
            .components()
            .any(|c| c == Component::ParentDir)
}

fn choose_transmission_remote_path(row: &TransmissionSyncRow) -> Result<PathBuf> {
    let dd = row.download_dir.trim();
    if dd.is_empty() || has_forbidden_path_syntax(dd) {
        return Err(MonarrError::Config(
            "empty or malformed Transmission downloadDir".into(),
        ));
    }
    let dd_path = Path::new(dd);
    if !dd_path.is_absolute() {
        return Err(MonarrError::Policy(
            "Transmission downloadDir must be absolute".into(),
        ));
    }
    let name = row.name.trim();
    if name.is_empty() || has_forbidden_path_syntax(name) {
        return Err(MonarrError::Policy(
            "empty or malformed Transmission torrent name".into(),
        ));
    }
    let name_path = Path::new(name);
    if name_path
        .file_name()
        .is_none_or(|n| n != name_path.as_os_str())
    {
        return Err(MonarrError::Policy(
            "malformed Transmission torrent name: must be a single path segment".into(),
        ));
    }
    Ok(dd_path.join(name_path))
}

fn is_row_complete_ready(row: &TransmissionSyncRow) -> bool {
    let state_ready = !matches!(row.status, 1 | 2);
    row.error == 0
        && state_ready
        && row.percent_done >= 1.0
        && row.left_until_done == 0
        && row.have_unchecked == 0
        && row.metadata_percent_complete == 1.0
}

impl TransmissionSyncState {
    pub(crate) fn hydrate(&mut self, rows: Vec<(String, String, String, i64, i64, bool, bool)>) {
        if self.hydrated_from_db {
            return;
        }
        self.hydrated_from_db = true;
        if rows.is_empty() {
            return;
        }
        for row in rows {
            let entry = TransmissionCheckpointEntry::from_db_tuple(row);
            if !entry.info_hash.is_empty() {
                if self.last_session_id.is_empty() && !entry.session_id.is_empty() {
                    self.last_session_id = entry.session_id.clone();
                }
                self.entries.insert(entry.info_hash.clone(), entry);
            }
        }
        self.initialized = true;
    }

    pub(crate) fn reconcile_rows<F>(
        &mut self,
        rows: Vec<TransmissionSyncRow>,
        session_id: &str,
        instance_id: &str,
        translate_path: F,
    ) -> Result<(
        Vec<TransferDeltaCompletion>,
        Vec<TransmissionCheckpointEntry>,
        Vec<String>,
    )>
    where
        F: Fn(&Path) -> Result<PathBuf>,
    {
        let mut seen_hashes = HashSet::with_capacity(rows.len());
        let mut seen_remote_ids: HashMap<String, String> = HashMap::with_capacity(rows.len());
        let mut completions = Vec::new();
        let mut dirty_entries = Vec::new();

        for row in rows {
            let hash = row.info_hash.trim().to_ascii_lowercase();
            if hash.len() != 40 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(MonarrError::Policy(
                    "invalid Transmission transfer identity during completion sync".into(),
                ));
            }
            if !seen_hashes.insert(hash.clone()) {
                return Err(MonarrError::Policy(
                    "duplicate Transmission info_hash during completion sync".into(),
                ));
            }
            let rid = row.remote_id.trim();
            if !rid.is_empty() {
                if let Some(other_hash) = seen_remote_ids.insert(rid.to_string(), hash.clone()) {
                    if other_hash != hash {
                        return Err(MonarrError::Policy(
                            "duplicate Transmission numeric id during completion sync".into(),
                        ));
                    }
                }
            }

            let complete_ready = is_row_complete_ready(&row);
            let prev = self.entries.get(&hash).cloned();

            let (next_was_complete, mut next_emitted, should_emit) = if !self.initialized {
                // Quiet initial snapshot: baseline existing completed transfers without emitting.
                (complete_ready, complete_ready, false)
            } else if !complete_ready {
                // Keep completed_emitted intact across transient short verification rechecks
                // when payload progress & generation dates have not regressed.
                let transient_recheck_only = prev.as_ref().is_some_and(|p| {
                    p.completed_emitted
                        && row.error == 0
                        && matches!(row.status, 1 | 2)
                        && row.percent_done >= 1.0
                        && row.left_until_done == 0
                        && (p.added_date == 0
                            || row.added_date == 0
                            || p.added_date == row.added_date)
                        && (p.done_date == 0 || row.done_date == 0 || p.done_date == row.done_date)
                });
                (false, transient_recheck_only, false)
            } else {
                match prev {
                    None => (true, false, true),
                    Some(ref p) => {
                        let same_session = !session_id.is_empty()
                            && !p.session_id.is_empty()
                            && p.session_id == session_id;
                        let date_reset = (p.added_date > 0
                            && row.added_date > 0
                            && p.added_date != row.added_date)
                            || (p.done_date > 0
                                && row.done_date > 0
                                && p.done_date != row.done_date
                                && p.completed_emitted);
                        let same_session_id_replaced = same_session
                            && !p.remote_id.is_empty()
                            && !row.remote_id.is_empty()
                            && p.remote_id != row.remote_id
                            && p.completed_emitted;
                        let is_fresh_generation =
                            !p.completed_emitted || date_reset || same_session_id_replaced;
                        (
                            true,
                            !is_fresh_generation && p.completed_emitted,
                            is_fresh_generation,
                        )
                    }
                }
            };

            if should_emit {
                match choose_transmission_remote_path(&row).and_then(|p| translate_path(&p)) {
                    Ok(save_path) => {
                        next_emitted = true;
                        let display_name = if row.name.trim().is_empty() {
                            hash.clone()
                        } else {
                            row.name.trim().to_string()
                        };
                        completions.push(TransferDeltaCompletion {
                            info_hash: hash.clone(),
                            name: display_name,
                            backend: monarr_core::TransferBackendKind::Transmission,
                            save_path,
                        });
                    }
                    Err(err) => {
                        warn!(
                            instance_id = %instance_id,
                            hash = %hash,
                            error = %err,
                            "skipping Transmission completion emit: invalid or unmapped path"
                        );
                    }
                }
            }

            let next_entry = TransmissionCheckpointEntry {
                info_hash: hash.clone(),
                remote_id: row.remote_id,
                session_id: session_id.to_string(),
                added_date: row.added_date,
                done_date: row.done_date,
                was_complete: next_was_complete,
                completed_emitted: next_emitted,
            };
            if prev.as_ref() != Some(&next_entry) {
                dirty_entries.push(next_entry.clone());
            }
            self.entries.insert(hash, next_entry);
        }

        let mut removed_hashes = Vec::new();
        let existing_keys: Vec<String> = self.entries.keys().cloned().collect();
        for existing_hash in existing_keys {
            if !seen_hashes.contains(&existing_hash) {
                self.entries.remove(&existing_hash);
                removed_hashes.push(existing_hash);
            }
        }
        removed_hashes.sort();

        self.initialized = true;
        if !session_id.is_empty() {
            self.last_session_id = session_id.to_string();
        }
        Ok((completions, dirty_entries, removed_hashes))
    }
}

#[derive(Clone)]
pub(crate) struct TransmissionSyncController {
    sync_lock: Arc<AsyncMutex<()>>,
    state: Arc<RwLock<TransmissionSyncState>>,
    checkpoint_db: Arc<StdRwLock<Option<Database>>>,
    db_attach_pending_hydrate: Arc<std::sync::atomic::AtomicBool>,
    completion_events: Arc<StdRwLock<Option<EventBus>>>,
}

impl Default for TransmissionSyncController {
    fn default() -> Self {
        Self {
            sync_lock: Arc::new(AsyncMutex::new(())),
            state: Arc::new(RwLock::new(TransmissionSyncState::default())),
            checkpoint_db: Arc::new(StdRwLock::new(None)),
            db_attach_pending_hydrate: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            completion_events: Arc::new(StdRwLock::new(None)),
        }
    }
}

impl TransmissionSyncController {
    pub(crate) fn attach_checkpoint_db(&self, db: Database) {
        *self
            .checkpoint_db
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Some(db);
        self.db_attach_pending_hydrate
            .store(true, std::sync::atomic::Ordering::SeqCst);
        if let Ok(mut st) = self.state.try_write() {
            st.hydrated_from_db = false;
            self.db_attach_pending_hydrate
                .store(false, std::sync::atomic::Ordering::SeqCst);
        }
    }

    pub(crate) fn attach_completion_events(&self, events: EventBus) {
        *self
            .completion_events
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Some(events);
    }

    fn db_handle(&self) -> Option<Database> {
        self.checkpoint_db
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub(crate) async fn poll_delta_completions(
        &self,
        backend: &TransmissionBackend,
    ) -> Result<Vec<TransferDeltaCompletion>> {
        let _guard = self.sync_lock.lock().await;
        let db_opt = self.db_handle();

        // Hydrate persisted checkpoints before touching network RPC (never hold SQLite across network calls).
        if self
            .db_attach_pending_hydrate
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            self.state.write().await.hydrated_from_db = false;
        }
        let needs_hydrate = !self.state.read().await.hydrated_from_db;
        if needs_hydrate {
            if let Some(ref db) = db_opt {
                match db
                    .load_transmission_sync_checkpoints(backend.instance_id())
                    .await
                {
                    Ok(saved) => {
                        self.state.write().await.hydrate(saved);
                    }
                    Err(err) => {
                        warn!(
                            instance_id = %backend.instance_id(),
                            error = %err,
                            "failed loading Transmission sync checkpoints; starting clean snapshot"
                        );
                        self.state.write().await.hydrated_from_db = true;
                    }
                }
            }
        }

        let args = backend
            .rpc_call(
                "torrent-get",
                serde_json::json!({
                    "fields": [
                        "id",
                        "hashString",
                        "name",
                        "status",
                        "error",
                        "downloadDir",
                        "leftUntilDone",
                        "percentDone",
                        "addedDate",
                        "doneDate",
                        "metadataPercentComplete",
                        "haveUnchecked"
                    ]
                }),
            )
            .await?;

        let raw_list = args
            .get("torrents")
            .cloned()
            .ok_or_else(|| MonarrError::Policy("missing Transmission inventory".into()))?;
        let parsed: Vec<RawTorrentGetRow> =
            serde_json::from_value(raw_list).map_err(|e| MonarrError::Transfer {
                backend: backend.name().into(),
                message: format!("invalid Transmission sync inventory: {e}"),
            })?;
        let rows: Vec<TransmissionSyncRow> = parsed
            .into_iter()
            .map(|r| TransmissionSyncRow {
                remote_id: format_remote_id(&r.id),
                info_hash: r.hash_string,
                name: r.name,
                status: r.status,
                error: r.error,
                download_dir: r.download_dir,
                left_until_done: r.left_until_done,
                percent_done: r.percent_done,
                added_date: r.added_date,
                done_date: r.done_date,
                metadata_percent_complete: r.metadata_percent_complete,
                have_unchecked: r.have_unchecked,
            })
            .collect();

        let session_id = backend.rpc_session.read().await.session_token().to_string();

        let mappings = backend.path_mappings();
        let (completions, dirty_entries, removed_hashes) = {
            let mut st = self.state.write().await;
            st.reconcile_rows(rows, &session_id, backend.instance_id(), |p| {
                if !mappings.is_empty() {
                    let matched = mappings.iter().any(|m| {
                        let rp = m.remote_prefix.trim();
                        !rp.is_empty() && p.starts_with(std::path::Path::new(rp))
                    });
                    if !matched {
                        return Err(MonarrError::Policy(format!(
                            "unmapped remote Transmission path '{}' with active path_mappings",
                            p.display()
                        )));
                    }
                }
                backend.translate_remote_to_local(p)
            })?
        };

        if (!dirty_entries.is_empty() || !removed_hashes.is_empty()) && db_opt.is_some() {
            if let Some(ref db) = db_opt {
                let tuples: Vec<(String, String, String, i64, i64, bool, bool)> = dirty_entries
                    .iter()
                    .map(TransmissionCheckpointEntry::as_db_tuple)
                    .collect();
                if let Err(err) = db
                    .save_transmission_sync_checkpoints(
                        backend.instance_id(),
                        &tuples,
                        &removed_hashes,
                    )
                    .await
                {
                    warn!(
                        instance_id = %backend.instance_id(),
                        error = %err,
                        "failed persisting Transmission sync checkpoints"
                    );
                }
            }
        }

        Ok(completions)
    }

    pub(crate) async fn handle_completion_webhook(
        &self,
        backend: &TransmissionBackend,
    ) -> Result<Vec<TransferDeltaCompletion>> {
        let completions = self.poll_delta_completions(backend).await?;
        if !completions.is_empty() {
            let bus_opt = self
                .completion_events
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            if let Some(bus) = bus_opt {
                for comp in &completions {
                    bus.publish(MonarrEvent::TransferCompleted {
                        info_hash: comp.info_hash.clone(),
                        name: comp.name.clone(),
                        backend: comp.backend,
                        save_path: comp.save_path.clone(),
                        at: chrono::Utc::now(),
                    });
                }
            }
        }
        Ok(completions)
    }
}
