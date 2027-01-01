//! A pause can last longer than a reboot. Revalidate the pieces that
//! would be advertised before starting another session for an inactive job.
use super::*;

impl NativeBtEngine {
    pub(super) async fn verify_inactive_claim(
        &self,
        entry: &Arc<TorrentRuntimeEntry>,
        epoch: u64,
    ) -> Result<()> {
        let interrupted =
            || MonarrError::Storage("transfer changed during resume verification".into());
        let _permit = self.admission.acquire(AdmissionKind::TorrentVerify).await?;
        let _paths = self.coordinator.path_changes.read().await;
        let old = entry.to_compact_state();
        let checked = entry.clone();
        let fragments = self.coordinator.partfile.clone();
        let resume_dir = self.cfg.resume_dir.clone();
        let (lost, layout) = tokio::task::spawn_blocking(move || {
            let map = checked.ensure_pieces_v1_loaded(&resume_dir)?;
            guard_legacy_path(&map.save_root)?;
            for file in &map.files {
                guard_legacy_path(&file.path)?;
            }
            let mut meta = checked.metainfo_arc();
            if meta.pieces_v1.is_empty() && !map.pieces_v1.is_empty() {
                Arc::make_mut(&mut meta).pieces_v1 = map.pieces_v1.to_vec();
            }
            let mut snapshot = old;
            let claim = Bitfield::from_hex(&snapshot.verified_bitfield_hex, map.piece_count)?;
            let verified = snapshot.restore_pieces(&meta, &fragments);
            let lost: Vec<_> = (0..map.piece_count as u32)
                .filter(|&i| claim.has(i) && !verified.has(i))
                .collect();
            Ok::<_, MonarrError>((lost, snapshot.verified_layout))
        })
        .await
        .map_err(|e| MonarrError::Internal(e.to_string()))??;

        if entry.lifecycle_epoch.load(Ordering::Acquire) != epoch {
            return Err(interrupted());
        }
        if lost.is_empty() {
            if let Some(layout) = layout {
                let _ = entry.verified_layout.set(layout);
            }
            return Ok(());
        }

        // Keep sound pieces and historical counters. A second click must
        // never turn a failed seed check into permission to overwrite data.
        {
            let mut state = entry.state.lock().map_err(|_| interrupted())?;
            if entry.lifecycle_epoch.load(Ordering::Acquire) != epoch {
                return Err(interrupted());
            }
            *state = TransferState::Error;
            entry.sync_state_atomic(*state);
            entry.resume_requires_recheck.store(true, Ordering::Release);
        }
        {
            let mut pk = entry.picker.lock().map_err(|_| interrupted())?;
            pk.invalidate_pieces(&lost);
            entry
                .downloaded_bytes
                .store(pk.verified_bytes(), Ordering::Release);
        }
        if let Ok(mut status) = entry.tracker_status.lock() {
            *status = Some(resume::RECHECK_MESSAGE.into());
        }
        entry.mark_dirty();
        let resume_dir = self.cfg.resume_dir.clone();
        let snapshot = entry.to_compact_state();
        tokio::task::spawn_blocking(move || save_compact_state(&resume_dir, &snapshot))
            .await
            .map_err(|e| MonarrError::Internal(e.to_string()))??;
        let _ = self
            .db
            .upsert_transfer(&Self::to_transfer_info(entry))
            .await;
        Err(MonarrError::Storage(resume::RECHECK_MESSAGE.into()))
    }
}
