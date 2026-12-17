use super::{db_err, Database, UsenetQueueIdentity};
use chrono::{DateTime, Utc};
use monarr_core::Result;
use rusqlite::{params, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

/// A queue position, independent of the generation currently occupying it.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct UsenetGroupSlot {
    pub top: bool,
    pub added_at: DateTime<Utc>,
    pub info_hash: String,
}

// The caller already checked this generation and its unbound queue identity
// under the writer lock. Validate the SAB fields even for a priority no-op.
fn set_sab_priority(
    tx: &Transaction<'_>,
    owner: &UsenetQueueIdentity,
    expected: i32,
    priority: i32,
) -> Result<bool> {
    // A checkpoint UPDATE compacts the article journal. A priority edit
    // cannot discard progress that has not yet reached a full checkpoint.
    let eligible: bool = tx
        .query_row(
            "SELECT EXISTS(
                SELECT 1 FROM usenet_jobs WHERE info_hash=?1 AND generation=?2
                  AND (?3=?4 OR NOT EXISTS(SELECT 1 FROM usenet_article_progress WHERE info_hash=?1))
                  AND CASE WHEN json_valid(checkpoint) THEN
                      json_type(checkpoint,'$.initial_sab_priority')='integer'
                      AND json_extract(checkpoint,'$.initial_sab_priority') BETWEEN -1 AND 2
                      AND json_extract(checkpoint,'$.duplicate') IS NULL
                      AND json_extract(checkpoint,'$.consumer') IS NULL
                      AND coalesce(json_type(checkpoint,'$.verified_handoff'),'false')='false'
                      AND coalesce(json_type(checkpoint,'$.at_front'),'false')='false'
                      AND json_type(checkpoint,'$.schedule.priority')='integer'
                      AND json_extract(checkpoint,'$.schedule.priority')=?3
                  END)",
            params![owner.info_hash, owner.generation, expected, priority],
            |row| row.get(0),
        )
        .map_err(db_err)?;
    if !eligible || expected == priority {
        return Ok(eligible);
    }
    Ok(tx
        .execute(
            "UPDATE usenet_jobs SET checkpoint=json_replace(checkpoint,'$.schedule.priority',?3)
             WHERE info_hash=?1 AND generation=?2",
            params![owner.info_hash, owner.generation, priority],
        )
        .map_err(db_err)?
        == 1)
}

impl Database {
    /// Each row supplies the owner, expected override and original intake slot.
    /// `order[dest]` is the index of the group moving into that position.
    /// Return the committed overrides in the original row order, or None if
    /// the permutation or any owner (including an unmoved one) was stale.
    pub async fn save_usenet_group_order(
        &self,
        rows: Vec<(
            UsenetQueueIdentity,
            Option<UsenetGroupSlot>,
            UsenetGroupSlot,
        )>,
        order: Vec<usize>,
    ) -> Result<Option<Vec<Option<UsenetGroupSlot>>>> {
        self.save_usenet_group_schedule(rows, order, None).await
    }

    /// Commit a move and an optional SAB priority change together. The
    /// triple contains a participating queue ID, old priority and new priority.
    pub async fn save_usenet_group_schedule(
        &self,
        rows: Vec<(
            UsenetQueueIdentity,
            Option<UsenetGroupSlot>,
            UsenetGroupSlot,
        )>,
        order: Vec<usize>,
        priority: Option<(i32, i32, i32)>,
    ) -> Result<Option<Vec<Option<UsenetGroupSlot>>>> {
        if rows.is_empty() || order.len() != rows.len() {
            return Ok(None);
        }
        let mut owners = HashSet::with_capacity(rows.len());
        let mut next = vec![None; rows.len()];
        for ((_, current, fallback), source) in rows.iter().zip(order) {
            let Some((owner, _, original)) = rows.get(source) else {
                return Ok(None);
            };
            // Visiting every distinct owner exactly once also rejects
            // duplicate indices and duplicate identities in the input.
            if !owner.unbound_only
                || !owners.insert(owner.id)
                || original.info_hash != owner.info_hash
                || original.added_at.to_rfc3339() != owner.generation
            {
                return Ok(None);
            }
            let slot = current.as_ref().unwrap_or(fallback);
            if slot != original {
                next[source] = Some(slot.clone());
            }
        }
        if priority.is_some_and(|(id, old, new)| {
            !owners.contains(&id) || !(-1..=2).contains(&old) || !(-1..=2).contains(&new)
        }) {
            return Ok(None);
        }

        self.with_conn(move |conn| {
            // Hold the writer lock across checks and updates. Catalog claims
            // can arrive independently of the engine's queue lock.
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(db_err)?;
            {
                let mut check = tx.prepare_cached(
                    "SELECT EXISTS(
                        SELECT 1 FROM usenet_queue_ids q JOIN usenet_jobs j USING(info_hash,generation)
                        WHERE q.id=?1 AND q.info_hash=?2 AND q.generation=?3 AND q.marker=?4
                          AND q.group_slot IS ?5 AND j.instance_id='usenet' AND j.removed=0
                          AND j.checkpoint IS NOT NULL AND j.manifest IS NULL
                          AND NOT EXISTS(SELECT 1 FROM transfer_bindings WHERE info_hash=?2))",
                ).map_err(db_err)?;
                let mut save = tx.prepare_cached(
                    "UPDATE usenet_queue_ids SET group_slot=?2 WHERE id=?1",
                ).map_err(db_err)?;
                for ((q, expected, _), slot) in rows.iter().zip(&next) {
                    let previous = expected.as_ref().map(serde_json::to_string).transpose().map_err(db_err)?;
                    let live: bool = check.query_row(
                        params![q.id, q.info_hash, q.generation, q.marker, previous],
                        |row| row.get(0),
                    ).map_err(db_err)?;
                    if !live {
                        return Ok(None);
                    }
                    if let Some((_, old, new)) = priority.filter(|(id, _, _)| *id == q.id) {
                        if !set_sab_priority(&tx, q, old, new)? {
                            return Ok(None);
                        }
                    }
                    if slot != expected {
                        let encoded = slot.as_ref().map(serde_json::to_string).transpose().map_err(db_err)?;
                        if save.execute(params![q.id, encoded]).map_err(db_err)? != 1 {
                            return Ok(None);
                        }
                    }
                }
            }
            tx.commit().map_err(db_err)?;
            Ok(Some(next))
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{NativeUsenetArticle, UsenetQueueLookup};
    use monarr_core::{TransferBackendKind, TransferInfo, TransferState};
    use serde_json::json;

    type Row = (
        UsenetQueueIdentity,
        Option<UsenetGroupSlot>,
        UsenetGroupSlot,
    );

    async fn rows(db: &Database) -> Result<Vec<Row>> {
        let lookup = UsenetQueueLookup::UnboundHashes(vec!["a".into(), "b".into(), "c".into()]);
        db.native_queue_identities(lookup)
            .await?
            .into_iter()
            .map(|q| {
                let intake = UsenetGroupSlot {
                    top: q.info_hash == "a",
                    added_at: q.generation.parse().map_err(db_err)?,
                    info_hash: q.info_hash.clone(),
                };
                Ok((q, None, intake))
            })
            .collect()
    }

    async fn fixture() -> Result<Database> {
        let db = Database::open_in_memory()?;
        for id in ["a", "b", "c"] {
            let info = TransferInfo {
                backend: TransferBackendKind::Usenet,
                instance_id: "usenet".into(),
                info_hash: id.into(),
                id: id.into(),
                added_at: Utc::now(),
                state: if id == "a" {
                    TransferState::Downloading
                } else {
                    TransferState::Paused
                },
                ..Default::default()
            };
            let mut checkpoint = json!({
                "info": info, "generation": 17, "at_front": false,
                "schedule":{"priority":1,"resume_at":"2099-01-01T12:00:00Z"},
                "file_states": [{"checks":{},"finalized":false,"sanitized_name":"movie.mkv",
                    "expected_size":8,"total_segments":2},{}]
            });
            if id != "c" {
                checkpoint["initial_sab_priority"] = json!(if id == "a" { 2 } else { 0 });
            }
            assert!(db.reserve_usenet_job(&info, &checkpoint).await?);
            if id == "a" {
                let owner = rows(&db).await?.pop().unwrap().0;
                db.save_usenet_queue_control(&info, &checkpoint, &owner, Some(vec![1]))
                    .await?;
                db.save_usenet_file_order(&owner, &[1, 0]).await?;
                db.save_native_usenet_article(
                    &info,
                    NativeUsenetArticle {
                        path_generation: 17,
                        file_index: 0,
                        segment_index: 1,
                        offset: 4,
                        size: 4,
                        crc32: 19,
                        expected_crc: None,
                    },
                )
                .await?;
            }
        }
        Ok(db)
    }

    #[tokio::test]
    async fn usenet_group_order_round_trip_preserves_file_controls_and_journal() -> Result<()> {
        let db = fixture().await?;
        let before = db.usenet_checkpoints("usenet").await?;
        assert_eq!(
            before[0]["file_states"][0]["checks"]["1"],
            json!([4, 4, 19])
        );
        assert_eq!(before[0]["file_states"][1]["paused"], true);
        assert_eq!(before[0]["file_order"], json!([1, 0]));
        let initial = rows(&db).await?;
        let expected = [1, 2, 0].map(|i| Some(initial[i].2.clone()));
        let saved = db
            .save_usenet_group_order(initial, vec![2, 0, 1])
            .await?
            .unwrap();
        assert_eq!(saved, expected);
        let mut moved = before.clone();
        for (row, slot) in moved.iter_mut().zip(&saved) {
            row["group_slot"] = json!(slot);
        }
        // A previous daemon's full checkpoint cannot reset an edited slot.
        let info = serde_json::from_value(before[1]["info"].clone()).map_err(db_err)?;
        db.save_usenet_job(&info, &before[1]).await?;
        assert_eq!(db.usenet_checkpoints("usenet").await?, moved);

        let mut restore = rows(&db).await?;
        for (row, slot) in restore.iter_mut().zip(saved) {
            row.1 = slot;
        }
        assert_eq!(
            db.save_usenet_group_order(restore, vec![1, 2, 0]).await?,
            Some(vec![None; 3])
        );
        assert_eq!(db.usenet_checkpoints("usenet").await?, before);
        Ok(())
    }

    #[tokio::test]
    async fn usenet_group_order_rejects_invalid_or_stale_permutations_atomically() -> Result<()> {
        let db = fixture().await?;
        let before = db.usenet_checkpoints("usenet").await?;
        for order in [vec![0, 1], vec![1, 1, 0], vec![1, 0, 3]] {
            assert!(db
                .save_usenet_group_order(rows(&db).await?, order)
                .await?
                .is_none());
        }
        let mut stale = rows(&db).await?;
        stale[2].1 = Some(stale[0].2.clone());
        assert!(db
            .save_usenet_group_order(stale, vec![1, 0, 2])
            .await?
            .is_none());
        assert_eq!(db.usenet_checkpoints("usenet").await?, before);

        // C stays in place, but a late catalog claim still fences the move.
        let snapshot = rows(&db).await?;
        db.with_conn(|conn| conn.execute_batch(
            "INSERT INTO catalog_items(id,kind,title,root_path,created_at,updated_at)
             VALUES('series','series','Fixture','/tv','now','now');
             INSERT INTO transfer_bindings(id,info_hash,catalog_item_id,release_title,created_at,updated_at)
             VALUES('local','c','series','Fixture','now','now');"
        ).map_err(db_err)).await?;
        assert!(db
            .save_usenet_group_order(snapshot, vec![1, 0, 2])
            .await?
            .is_none());
        assert_eq!(db.usenet_checkpoints("usenet").await?, before);
        Ok(())
    }

    #[tokio::test]
    async fn usenet_group_order_sab_priority_preserves_pause_deadline_and_progress() -> Result<()> {
        let db = fixture().await?;
        let mut expected = db.usenet_checkpoints("usenet").await?;
        let initial = rows(&db).await?;
        let a = initial[0].0.id;
        let b = initial[1].0.id;
        // Reasserting the same priority must not compact A's journal.
        assert_eq!(
            db.save_usenet_group_schedule(initial, vec![0, 1, 2], Some((a, 1, 1)))
                .await?,
            Some(vec![None; 3])
        );
        let saved = db
            .save_usenet_group_schedule(rows(&db).await?, vec![1, 0, 2], Some((b, 1, -1)))
            .await?
            .unwrap();
        assert_eq!(saved[0].as_ref().unwrap().info_hash, "b");
        assert_eq!(saved[1].as_ref().unwrap().info_hash, "a");
        assert_eq!(saved[2], None);
        expected[0]["group_slot"] = json!(saved[0]);
        expected[1]["group_slot"] = json!(saved[1]);
        expected[1]["schedule"]["priority"] = json!(-1);
        assert_eq!(db.usenet_checkpoints("usenet").await?, expected);
        Ok(())
    }

    #[tokio::test]
    async fn usenet_group_order_sab_rejects_stale_or_invalid_priority_atomically() -> Result<()> {
        let db = fixture().await?;
        let before = db.usenet_checkpoints("usenet").await?;
        let initial = rows(&db).await?;
        let a = initial[0].0.id;
        let b = initial[1].0.id;
        let c = initial[2].0.id;
        // Journaled target, stale rank, unsupported priority, non-SAB
        // target and a queue ID outside the supplied permutation.
        for edit in [(a, 1, 2), (b, 0, 2), (b, 1, -2), (c, 1, 2), (c + 1, 1, 2)] {
            assert!(db
                .save_usenet_group_schedule(rows(&db).await?, vec![1, 0, 2], Some(edit))
                .await?
                .is_none());
            assert_eq!(db.usenet_checkpoints("usenet").await?, before);
        }
        let info = serde_json::from_value(before[1]["info"].clone()).map_err(db_err)?;
        for (key, value) in [
            ("initial_sab_priority", json!(true)),
            ("initial_sab_priority", json!(3)),
            ("verified_handoff", json!(true)),
            ("duplicate", json!({})),
            ("schedule", json!({"priority":1.0})),
            ("schedule", json!({"priority":"1"})),
        ] {
            let mut malformed = before[1].clone();
            malformed[key] = value;
            db.save_usenet_job(&info, &malformed).await?;
            assert!(db
                .save_usenet_group_schedule(rows(&db).await?, vec![1, 0, 2], Some((b, 1, 1)))
                .await?
                .is_none());
            let mut expected = before.clone();
            expected[1] = malformed;
            assert_eq!(db.usenet_checkpoints("usenet").await?, expected);
        }
        Ok(())
    }

    #[tokio::test]
    async fn usenet_group_order_rolls_back_a_late_sql_failure() -> Result<()> {
        let db = fixture().await?;
        let before = db.usenet_checkpoints("usenet").await?;
        db.with_conn(|conn| {
            conn.execute_batch(
                "CREATE TRIGGER deny_move BEFORE UPDATE OF group_slot ON usenet_queue_ids
             WHEN NEW.info_hash='c' BEGIN SELECT RAISE(ABORT,'late failure'); END;",
            )
            .map_err(db_err)
        })
        .await?;
        let initial = rows(&db).await?;
        let b = initial[1].0.id;
        assert!(db
            .save_usenet_group_schedule(initial, vec![2, 0, 1], Some((b, 1, 2)))
            .await
            .is_err());
        assert_eq!(db.usenet_checkpoints("usenet").await?, before);
        Ok(())
    }
}
