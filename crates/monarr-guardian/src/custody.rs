//! Scheduled, protective metadata only. The private evidence never confers
//! permission to submit, publish, detach, or remove a file.
use super::{alternate_custody, pack_custody, GuardianEngine};
use monarr_core::{MonarrError, Result, ScheduledWritePermit, TransferBackend};
use monarr_db::{
    rusqlite::{self, OptionalExtension, Transaction},
    Database,
};
use serde_json::{json, Value};
use std::sync::Arc;

fn db_err(error: rusqlite::Error) -> MonarrError {
    MonarrError::Database(error.to_string())
}

fn record(tx: &Transaction<'_>, key: &str, value: Value) -> Result<bool> {
    let prior: Option<String> = tx
        .query_row(
            "SELECT value_json FROM kv_settings WHERE key=?1",
            [key],
            |r| r.get(0),
        )
        .optional()
        .map_err(db_err)?;
    if prior.as_deref() == Some(value.to_string().as_str()) {
        return Ok(false);
    }
    Database::set_kv_tx(tx, key, &value)?;
    Ok(true)
}

fn hold_pack(tx: &Transaction<'_>, p: &pack_custody::PackConflict) -> Result<bool> {
    tx.execute("INSERT OR IGNORE INTO transfer_resolution_holds(source,row_key,reason)
        VALUES('binding',?1,'Multiple files claim the same episode. Review the episode order before importing or removing files.')",
        [&p.binding_id]).map_err(db_err)?;
    record(
        tx,
        &format!("guardian.pack_conflict.v1.{}", p.binding_id),
        json!({"catalog_item_id":p.catalog_item_id, "info_hash":p.info_hash, "role":"season_pack",
               "allow_delete":false,"allow_reimport":false}),
    )
}

impl GuardianEngine {
    pub(super) async fn review_custody(&self) -> Result<()> {
        if self.mutation_policy().lock_runtime_mutations {
            return Ok(());
        }
        let gate = self.scheduled_write_gate();
        let permit =
            ScheduledWritePermit::acquire(gate.as_deref(), "guardian_pack_review", None).await?;
        let conflicts = self
            .db
            .with_conn_background(|conn| {
                let tx = conn.transaction().map_err(db_err)?;
                let mut changed = 0;
                for pack in pack_custody::review_packs(&tx).map_err(db_err)? {
                    changed += usize::from(hold_pack(&tx, &pack)?);
                }
                tx.commit().map_err(db_err)?;
                Ok(changed)
            })
            .await?;
        drop(permit);
        if conflicts > 0 {
            tracing::warn!(
                conflicts,
                "held conflicting season pack assignments for review"
            );
        }

        let hashes = alternate_custody::alternate_hashes(&self.db).await?;
        if hashes.is_empty() {
            return Ok(());
        }
        let matched = |status: Option<Value>| {
            status.is_some_and(|s| s["status"] == "matched" && s["write_access"] == false)
        };
        if !matched(self.transfers.retained_status().await?) {
            return Ok(());
        }
        let clients = self.transfers.qbit_backends().await;
        if clients.is_empty() {
            return Ok(());
        }
        let mut live = Vec::new();
        for hash in hashes {
            let mut matched_rows = Vec::new();
            for client in &clients {
                if let Ok(detail) = client.inspect_transfer(&hash).await {
                    let row = detail.info;
                    if row.info_hash != hash || row.instance_id != client.instance_id() {
                        return Ok(());
                    }
                    matched_rows.push(row);
                }
            }
            let [row] = matched_rows.as_slice() else {
                return Ok(());
            };
            live.push(row.clone());
        }
        let pairs = alternate_custody::review_alternates(&self.db, &live).await?;
        if pairs.is_empty() || self.mutation_policy().lock_runtime_mutations {
            return Ok(());
        }
        let _permit =
            ScheduledWritePermit::acquire(gate.as_deref(), "guardian_seed_review", None).await?;
        let now = self.transfers.qbit_backends().await;
        if now.len() != clients.len()
            || now.iter().zip(&clients).any(|(a, b)| !Arc::ptr_eq(a, b))
            || !matched(self.transfers.retained_status().await?)
        {
            return Ok(());
        }
        self.db.with_conn_background(move |conn| {
            let tx = conn.transaction().map_err(db_err)?;
            for seed in pairs {
                if seed.recheck(&tx)? {
                    record(&tx, &format!("guardian.alternate_seed.v1.{}", seed.binding_id),
                        json!({"role":"alternate_seed","allow_delete":false,"allow_reimport":false,"observation":seed}))?;
                }
            }
            tx.commit().map_err(db_err)
        }).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pack_custody_keeps_prior_holds_and_is_idempotent() -> Result<()> {
        let mut db = rusqlite::Connection::open_in_memory().map_err(db_err)?;
        db.execute_batch("CREATE TABLE transfer_resolution_holds(source TEXT, row_key TEXT, reason TEXT, PRIMARY KEY(source,row_key));
            INSERT INTO transfer_resolution_holds VALUES('binding','a','original hold');
            CREATE TABLE kv_settings(key TEXT PRIMARY KEY,value_json TEXT,updated_at TEXT);").map_err(db_err)?;
        let tx = db.transaction().map_err(db_err)?;
        for id in ["a", "b"] {
            let pack = pack_custody::PackConflict {
                binding_id: id.into(),
                info_hash: "ab".repeat(20),
                catalog_item_id: "show".into(),
            };
            assert!(hold_pack(&tx, &pack)?);
            assert!(!hold_pack(&tx, &pack)?);
        }
        let state:(usize,String)=tx.query_row("SELECT count(*),max(CASE WHEN row_key='a' THEN reason END) FROM transfer_resolution_holds",[],|r|Ok((r.get(0)?,r.get(1)?))).map_err(db_err)?;
        assert_eq!(state, (2, "original hold".to_owned()));
        Ok(())
    }
}
