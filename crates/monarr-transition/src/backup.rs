//! A path alone does not prove that a transition has a recoverable snapshot.
use monarr_core::{MonarrError, Result};
use serde_json::Value;
use std::path::PathBuf;

pub async fn verify_transition_backup(
    path: PathBuf,
    snapshot_id: &str,
    state: Value,
) -> Result<()> {
    let key = format!("transition:snapshot_state:{snapshot_id}");
    tokio::task::spawn_blocking(move || {
        let meta = std::fs::symlink_metadata(&path)?;
        if !meta.is_file() {
            return Err(MonarrError::Storage(
                "Expected a regular transition backup file".into(),
            ));
        }
        let Some((_tmp, db, _warning)) =
            crate::harvesters::open_sqlite_snapshot_with_warning(&path)?
        else {
            return Err(MonarrError::Storage(
                "Expected an existing transition backup file".into(),
            ));
        };
        let err = |e: rusqlite::Error| {
            MonarrError::Database(format!("Cannot validate transition backup: {e}"))
        };
        db.execute_batch("PRAGMA query_only = ON; PRAGMA trusted_schema = OFF;")
            .map_err(err)?;
        let check: String = db
            .query_row("PRAGMA quick_check", [], |r| r.get(0))
            .map_err(err)?;
        let saved: String = db
            .query_row(
                "SELECT value_json FROM kv_settings WHERE key = ?1",
                [key],
                |r| r.get(0),
            )
            .map_err(err)?;
        if check != "ok" || serde_json::from_str::<Value>(&saved).ok().as_ref() != Some(&state) {
            return Err(MonarrError::Database(
                "Damaged or mismatched transition backup".into(),
            ));
        }
        Ok(())
    })
    .await
    .map_err(|e| MonarrError::Internal(format!("Transition backup validation failed: {e}")))?
}
