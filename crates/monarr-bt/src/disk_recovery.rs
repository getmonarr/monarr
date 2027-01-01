use crate::resume::save_compact_state;
use crate::storage_io::{classify_disk_fault, DiskFaultKind};
use crate::swarm::{SwarmCoordinator, TorrentRuntimeEntry};
use monarr_core::TransferState;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};

/// Consecutive transient write failures tolerated before a torrent is stopped. Each one costs
/// a re-download of a piece, so the bound is what keeps a sick disk from burning the swarm's
/// upload indefinitely.
pub(crate) const MAX_TRANSIENT_DISK_FAULTS: u32 = 3;

/// First delay of the storage recovery probe; doubles up to `DISK_FAULT_PROBE_MAX`.
#[cfg(not(test))]
pub(crate) const DISK_FAULT_PROBE_BASE: Duration = Duration::from_secs(60);
#[cfg(test)]
pub(crate) const DISK_FAULT_PROBE_BASE: Duration = Duration::from_millis(50);
pub(crate) const DISK_FAULT_PROBE_MAX: Duration = Duration::from_secs(600);

#[derive(Debug, Default)]
pub(crate) struct DiskFaultState {
    /// Write failures since the last successful piece write.
    pub consecutive: u32,
    /// Set while the torrent is stopped on a storage fault and a recovery probe owns it.
    pub stopped_on: Option<DiskFaultKind>,
    /// Lifecycle epoch of the fault stop that owns `stopped_on` and its recovery probe.
    pub owner_epoch: Option<u64>,
    /// Fault stops since the last successful piece write. A disk that fails again right after
    /// a recovery is probed more slowly each time, bounding `stopped`/`started` churn.
    pub recurrences: u32,
}

impl DiskFaultState {
    /// Clear active stop/fault state, optionally resetting recurrence backoff.
    pub(crate) fn clear_stop(&mut self, reset_recurrences: bool) {
        self.consecutive = 0;
        self.stopped_on = None;
        self.owner_epoch = None;
        if reset_recurrences {
            self.recurrences = 0;
        }
    }
}

impl SwarmCoordinator {
    /// A verified piece could not be written. Nothing was counted as downloaded, so tracker
    /// stats stay honest, but every retry re-downloads a piece from the swarm. A hard fault
    /// (full, denied, missing) or `MAX_TRANSIENT_DISK_FAULTS` failures in a row therefore stop
    /// the torrent and hand it to a recovery probe that resumes it once storage works again.
    pub(crate) fn on_piece_write_failed(
        &self,
        entry: &Arc<TorrentRuntimeEntry>,
        err: &monarr_core::MonarrError,
    ) {
        if entry.current_state() != TransferState::Downloading {
            return;
        }
        if crate::storage_io::is_protected_payload_error(err) {
            if self.stop_on_local_fault(entry, "protected_payload_stop", format!("error: {err}")) {
                self.invalidate_entry_disk_state(entry);
                self.telemetry
                    .disk_fault_stops
                    .fetch_add(1, Ordering::Relaxed);
            }
            return;
        }
        let kind = classify_disk_fault(err);
        {
            let Ok(mut df) = entry.disk_fault.lock() else {
                return;
            };
            df.consecutive = df.consecutive.saturating_add(1);
            if !kind.is_hard() && df.consecutive < MAX_TRANSIENT_DISK_FAULTS {
                return;
            }
            if df.stopped_on.is_some() {
                return;
            }
            df.stopped_on = Some(kind);
            df.owner_epoch = None;
            df.recurrences = df.recurrences.saturating_add(1);
        }
        let status = format!(
            "error: {} ({}); will resume automatically when storage recovers",
            kind.as_str(),
            crate::swarm::redact_error_urls_pub(&err.to_string())
        );
        if !self.stop_on_local_fault(entry, "disk_fault_auto_stop", status) {
            if let Ok(mut df) = entry.disk_fault.lock() {
                if df.owner_epoch.is_none() {
                    df.stopped_on = None;
                    df.owner_epoch = None;
                }
            }
            return;
        }
        entry.mark_dirty();
        let fault_epoch = entry.lifecycle_epoch.load(Ordering::Acquire);
        let owned = entry.disk_fault.lock().is_ok_and(|mut df| {
            if df.stopped_on.is_some()
                && df.owner_epoch.is_none()
                && entry.lifecycle_epoch.load(Ordering::Acquire) == fault_epoch
            {
                df.owner_epoch = Some(fault_epoch);
                true
            } else {
                false
            }
        });
        self.telemetry
            .disk_fault_stops
            .fetch_add(1, Ordering::Relaxed);
        self.invalidate_entry_disk_state(entry);
        if owned {
            self.spawn_disk_fault_recovery(entry, fault_epoch);
        }
    }

    /// Probe storage with backoff while the torrent sits in `Error` on a disk fault and resume
    /// it when writes work again. Gives up silently if anything else changes the torrent's
    /// lifecycle (user pause/remove/resume) or shutdown begins, so it never fights an operator
    /// decision or wipes newer fault state.
    pub(crate) fn spawn_disk_fault_recovery(
        &self,
        entry: &Arc<TorrentRuntimeEntry>,
        fault_epoch: u64,
    ) {
        let run_cancel = self.run_cancel_token();
        if run_cancel.is_cancelled() {
            return;
        }
        let coord = self.clone();
        let entry = Arc::clone(entry);
        tokio::spawn(async move {
            let recurrences = entry.disk_fault.lock().map_or(1, |df| df.recurrences);
            let mut delay = DISK_FAULT_PROBE_BASE
                .saturating_mul(1u32 << recurrences.saturating_sub(1).min(8))
                .min(DISK_FAULT_PROBE_MAX);
            loop {
                tokio::select! {
                    biased;
                    _ = run_cancel.cancelled() => return,
                    _ = tokio::time::sleep(delay) => {}
                }
                delay = (delay * 2).min(DISK_FAULT_PROBE_MAX);
                let still_ours = !run_cancel.is_cancelled()
                    && entry.lifecycle_epoch.load(Ordering::Acquire) == fault_epoch
                    && entry.current_state() == TransferState::Error
                    && entry.disk_fault.lock().is_ok_and(|df| {
                        df.stopped_on.is_some() && df.owner_epoch == Some(fault_epoch)
                    });
                if !still_ours {
                    return;
                }
                if entry.files_deleted.read().is_ok_and(|g| *g) {
                    return;
                }
                let save_path = entry.save_path_buf();
                let meta = entry.metainfo_arc();
                let reserve = {
                    let gib = coord.cfg.min_free_disk_gib;
                    if gib.is_finite() && gib > 0.0 {
                        (gib * 1024.0 * 1024.0 * 1024.0) as u64
                    } else {
                        0
                    }
                };
                let need = reserve.saturating_add(meta.piece_length.saturating_mul(2));
                let probe = tokio::task::spawn_blocking(move || {
                    crate::storage_io::probe_storage_writable(&save_path, need)
                })
                .await;
                if !matches!(probe, Ok(Ok(()))) {
                    continue;
                }
                if run_cancel.is_cancelled() {
                    return;
                }
                // Re-check under the state lock: an operator may have acted during the probe.
                let resumed_epoch = entry.state.lock().ok().and_then(|mut st| {
                    if !run_cancel.is_cancelled()
                        && !entry.files_deleted.read().is_ok_and(|g| *g)
                        && *st == TransferState::Error
                        && entry.lifecycle_epoch.load(Ordering::Acquire) == fault_epoch
                    {
                        *st = TransferState::Downloading;
                        entry.sync_state_atomic(TransferState::Downloading);
                        let next_epoch = entry.advance_lifecycle_epoch();
                        if let Ok(mut df) = entry.disk_fault.lock() {
                            if df.owner_epoch == Some(fault_epoch) {
                                df.clear_stop(false);
                            }
                        }
                        Some(next_epoch)
                    } else {
                        None
                    }
                });
                let Some(resumed_epoch) = resumed_epoch else {
                    return;
                };
                entry.mark_dirty();
                coord.invalidate_entry_disk_state(&entry);
                info!(
                    info_hash = %meta.info_hash_v1_hex,
                    "storage recovered; resuming torrent stopped on disk fault"
                );
                coord
                    .telemetry
                    .disk_fault_recoveries
                    .fetch_add(1, Ordering::Relaxed);
                coord.telemetry.record_security_event(
                    "disk_fault_recovered",
                    "info",
                    None,
                    Some(meta.info_hash_v1_hex.as_str()),
                    "storage writable again; torrent resumed",
                );
                let announce_delay = entry
                    .tracker
                    .lock()
                    .ok()
                    .and_then(|tr| {
                        tr.last_announce_at.map(|last| {
                            let min_wait = Duration::from_secs(tr.min_interval_secs);
                            min_wait.saturating_sub(Instant::now().saturating_duration_since(last))
                        })
                    })
                    .unwrap_or(Duration::ZERO);
                coord
                    .start_swarm_with_delay(Arc::clone(&entry), announce_delay)
                    .await;
                if entry.lifecycle_epoch.load(Ordering::Acquire) == resumed_epoch
                    && !entry.files_deleted.read().is_ok_and(|g| *g)
                {
                    let resume_dir = coord.cfg.resume_dir.clone();
                    let snapshot = entry.to_compact_state();
                    let del_gate = Arc::clone(&entry.files_deleted);
                    tokio::task::spawn_blocking(move || {
                        let Ok(g) = del_gate.read() else {
                            return;
                        };
                        if *g {
                            return;
                        }
                        let _ = save_compact_state(&resume_dir, &snapshot);
                    });
                }
                return;
            }
        });
    }

    pub async fn check_low_disk_space_and_pause(&self, entry: &Arc<TorrentRuntimeEntry>) -> bool {
        let min_free_gib = self.cfg.min_free_disk_gib;
        if !min_free_gib.is_finite() || min_free_gib <= 0.0 {
            return false;
        }
        if entry.current_state() != TransferState::Downloading {
            return false;
        }
        let reserve_f64 = min_free_gib * 1024.0 * 1024.0 * 1024.0;
        let reserve_bytes = if reserve_f64 >= u64::MAX as f64 {
            u64::MAX
        } else {
            reserve_f64 as u64
        };
        let save_path = entry.save_path_buf();
        let avail = match tokio::task::spawn_blocking(move || {
            crate::storage_io::available_disk_bytes(&save_path)
        })
        .await
        {
            Ok(Ok(bytes)) => bytes,
            Ok(Err(e)) => {
                debug!(error = %e, "mid-download free-space probe failed");
                return false;
            }
            Err(e) => {
                debug!(error = %e, "mid-download free-space join error");
                return false;
            }
        };
        if avail >= reserve_bytes {
            return false;
        }

        let paused = {
            let Ok(mut st) = entry.state.lock() else {
                return false;
            };
            if *st != TransferState::Downloading {
                false
            } else {
                *st = TransferState::Paused;
                entry.sync_state_atomic(TransferState::Paused);
                entry.advance_lifecycle_epoch();
                true
            }
        };
        if !paused {
            return false;
        }
        entry.mark_dirty();

        let avail_mib = avail / (1024 * 1024);
        let min_mib = reserve_bytes / (1024 * 1024);
        let msg = format!(
            "paused: low free disk space ({avail_mib} MiB available < {min_mib} MiB reserve)"
        );
        if let Ok(mut ts) = entry.tracker_status.lock() {
            *ts = Some(msg.clone());
        }
        self.telemetry
            .record_security_event("low_disk_space_auto_pause", "warn", None, None, msg);
        let meta = entry.metainfo_arc();
        warn!(
            info_hash = %meta.info_hash_v1_hex,
            avail_mib,
            min_mib,
            "mid-download disk space below minimum reserve; auto-pausing torrent"
        );
        self.stop_swarm_detached(entry, true);
        true
    }
}
