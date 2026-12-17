//! The same pinned protection checks apply on startup and on dashboard reads.
use monarr_clients::retained::Retained;
use monarr_core::{MonarrError, Result};
use monarr_db::rusqlite::{OptionalExtension, Transaction};
use monarr_kernel::control::JobMetrics;
use serde_json::Value;
use std::collections::HashSet;

#[derive(Debug)]
pub(super) struct Protected {
    downloads: u64,
    selections: u64,
}

impl Protected {
    // These counts describe existing custody only. They never remove a hold
    // from the queue or change the decision for a proposed reassignment.
    pub(super) fn reviewed(
        tx: &Transaction<'_>,
        plan: &Retained,
        jobs: JobMetrics,
    ) -> Option<Self> {
        let downloads = plan.records.len() as u64;
        let selections = plan
            .records
            .iter()
            .try_fold(0u64, |n, row| n.checked_add(row.slot_count as u64))?;
        if downloads == 0 || jobs.active != 0 || jobs.held != downloads.checked_add(selections)? {
            return None;
        }
        let unconfirmed: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM torrent_attempts WHERE remote_id IS NULL AND ended_at IS NULL)",
            [], |row| row.get(0),
        ).ok()?;
        if unconfirmed {
            return None;
        }
        verify_bindings(tx, Some(plan)).ok()?;
        // A pack conflict can reuse an existing hold. Recheck the reviewed
        // episodes, including absent downloads, even if the totals still match.
        let mut seen = HashSet::new();
        for row in &plan.records {
            if seen.insert(&row.catalog_item_id) {
                monarr_db::video_reservations::ensure_catalog_acquisition_allowed(
                    tx,
                    &row.catalog_item_id,
                )
                .ok()?;
            }
        }
        Some(Self {
            downloads,
            selections,
        })
    }

    pub(super) fn current_handoff(&self, inventory: &Value, running: bool) -> Option<String> {
        if !running
            || inventory["status"] != "matched"
            || inventory["drift"] != 0
            || inventory["write_access"] != false
            || inventory["seeding"]
                .as_u64()?
                .checked_add(inventory["missing_protected"].as_u64()?)?
                != self.downloads
        {
            return None;
        }
        Some(format!(
            "TV and movie automation is live. {} holds protect {} downloads and {} file selections. Reassignment remains blocked.",
            self.downloads + self.selections, self.downloads, self.selections
        ))
    }
}

pub(super) fn verify_bindings(tx: &Transaction<'_>, plan: Option<&Retained>) -> Result<()> {
    let err = || MonarrError::Policy("retained transfer evidence changed".into());
    let pinned: Option<String> = tx
        .query_row(
            "SELECT json_extract(value_json,'$.manifest_sha256') FROM kv_settings
         WHERE key='bt.retained.v1'",
            [],
            |r| r.get(0),
        )
        .optional()
        .map_err(|_| err())?;
    if pinned.as_deref() != plan.map(|p| p.digest.as_str()) {
        return Err(err());
    }
    let Some(plan) = plan else { return Ok(()) };
    let mut check = tx
        .prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM transfer_bindings b
             JOIN transfer_resolution_holds h ON h.source='binding' AND h.row_key=b.id
             JOIN catalog_items c ON c.id=b.catalog_item_id
             WHERE b.id=?1 AND lower(b.info_hash)=?2 AND b.catalog_item_id=?3
               AND b.attempt_id='' AND b.hnr_protected=1 AND b.blocklisted=0
               AND b.state IN ('held','seeding') AND c.kind IN ('movie','tv')
               AND NOT monarr_restricted_kind(c.kind))
             AND NOT EXISTS(SELECT 1 FROM torrent_attempts WHERE lower(info_hash)=?2)
             AND NOT EXISTS(SELECT 1 FROM transfer_bindings
                            WHERE lower(info_hash)=?2 AND id<>?1)
             AND (SELECT count(*) FROM transfer_file_bindings WHERE binding_id=?1)=?4
             AND (SELECT count(*) FROM transfer_file_bindings f
                  JOIN transfer_resolution_holds h ON h.source='slot'
                    AND h.row_key=f.info_hash||':'||f.file_index
                  WHERE f.binding_id=?1 AND lower(f.info_hash)=?2
                    AND f.catalog_item_id=?3)=?4",
        )
        .map_err(|_| err())?;
    for row in &plan.records {
        let matches: bool = check
            .query_row(
                monarr_db::rusqlite::params![
                    row.binding_id,
                    row.info_hash,
                    row.catalog_item_id,
                    row.slot_count
                ],
                |r| r.get(0),
            )
            .map_err(|_| err())?;
        if !matches {
            return Err(err());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn completed_handoff_requires_exact_protections_and_keeps_reassignment_blocked() {
        let db = monarr_db::Database::open_in_memory().unwrap();
        db.with_conn(|conn| {
            conn.execute_batch(r#"
                INSERT INTO catalog_items(id,kind,title,root_path,created_at,updated_at)
                  VALUES ('show','tv','Show','/tv/show','1','1');
                INSERT INTO kv_settings VALUES ('bt.retained.v1','{"manifest_sha256":"pinned"}','1');
                INSERT INTO transfer_bindings
                  (id,info_hash,catalog_item_id,release_title,state,hnr_protected,created_at,updated_at)
                  VALUES ('one','abc','show','One','seeding',1,'1','1');
                INSERT INTO transfer_file_bindings
                  (binding_id,info_hash,file_index,relative_path,size_bytes,catalog_item_id,match_source,confidence,updated_at)
                  VALUES ('one','abc',0,'one.mkv',100,'show','reviewed',1,'1');
                INSERT INTO transfer_resolution_holds VALUES
                  ('binding','one','retain'), ('slot','abc:0','retain');
            "#).unwrap();
            Ok(())
        }).await.unwrap();
        let queues = crate::runtime::control::job_metrics::cutover_queues(&db)
            .await
            .unwrap();
        assert_eq!(queues.check().0, "block");
        assert_eq!(queues.acquisition.held, 2);
        db.with_conn(move |conn| {
            let tx = conn.transaction().unwrap();
            let mut plan: Retained = serde_json::from_value(json!({
                "version":1, "instance_id":"client", "endpoint_sha256":"endpoint", "evidence_sha256":"proof",
                "records":[{"binding_id":"one","catalog_item_id":"show","info_hash":"abc",
                            "group":"single_match","slot_count":1,"generation":"generation"}]
            })).unwrap();
            let jobs = queues.acquisition;
            assert!(Protected::reviewed(&tx, &plan, jobs).is_none());
            plan.digest = "pinned".into();
            let verified = Protected::reviewed(&tx, &plan, jobs).unwrap();
            let inventory = json!({"status":"matched","drift":0,"seeding":1,"missing_protected":0,"write_access":false});
            assert!(verified.current_handoff(&inventory, true).unwrap().contains("Reassignment remains blocked"));
            assert!(verified.current_handoff(&inventory, false).is_none());
            for (key, value) in [("drift",json!(1)),("status",json!("unavailable")),
                                 ("seeding",json!(0)),("write_access",json!(true))] {
                let mut stale = inventory.clone();
                stale[key] = value;
                assert!(verified.current_handoff(&stale, true).is_none());
            }
            for extra in [JobMetrics { held: 3, active: 0 }, JobMetrics { held: 2, active: 1 }] {
                assert!(Protected::reviewed(&tx, &plan, extra).is_none());
            }
            tx.execute("INSERT INTO kv_settings VALUES ('guardian.pack_conflict.v1.one','{}','1')", []).unwrap();
            assert!(Protected::reviewed(&tx, &plan, jobs).is_none());
            // A lost selection replaced by an unrelated hold must never pass on counts alone.
            tx.execute_batch("DELETE FROM kv_settings WHERE key='guardian.pack_conflict.v1.one';
                UPDATE transfer_resolution_holds SET row_key='other:0' WHERE source='slot';").unwrap();
            assert!(Protected::reviewed(&tx, &plan, jobs).is_none());
            Ok(())
        }).await.unwrap();
    }
}
