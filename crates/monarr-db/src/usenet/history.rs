//! History assessments affect duplicate selection only. The original transfer
//! result, manifest and catalog receipts remain independent of every mark.
use super::{
    db_err, parked_snapshot, replace_checkpoint, unbound_checkpoint, Database, UsenetQueueIdentity,
};
use monarr_core::{
    Result, TransferBackendKind, TransferInfo, TransferState, UsenetDuplicateMode,
    UsenetDuplicatePolicy, UsenetHistoryMark,
};
use rusqlite::{params, OptionalExtension, Transaction, TransactionBehavior};
use serde::Deserialize;
use serde_json::Value;

pub(super) struct Owner {
    id: i32,
    marker: String,
    hash: String,
    generation: String,
}

impl Owner {
    pub(super) fn unbound(q: &UsenetQueueIdentity) -> Option<Self> {
        q.unbound_only.then(|| Self {
            id: q.id,
            marker: q.marker.clone(),
            hash: q.info_hash.clone(),
            generation: q.generation.clone(),
        })
    }

    pub(super) fn owns(&self, info: &TransferInfo) -> bool {
        info.backend == TransferBackendKind::Usenet
            && info.instance_id == "usenet"
            && info.id == self.hash
            && info.info_hash == self.hash
            && info.added_at.to_rfc3339() == self.generation
    }

    pub(super) fn load(&self, tx: &Transaction<'_>, completed: bool) -> Result<Option<Value>> {
        let current: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM usenet_queue_ids
               WHERE id=?1 AND info_hash=?2 AND generation=?3 AND marker=?4)",
                params![self.id, self.hash, self.generation, self.marker],
                |row| row.get(0),
            )
            .map_err(db_err)?;
        if !current {
            return Ok(None);
        }
        if !completed {
            return unbound_checkpoint(tx, &self.hash, &self.generation);
        }
        // A completed job must already have proof. Do not recapture it from
        // a path that may have changed since completion.
        let raw = tx
            .query_row(
                "SELECT checkpoint FROM usenet_jobs
             WHERE info_hash=?1 AND generation=?2 AND instance_id='usenet' AND removed=0
               AND manifest IS NOT NULL AND checkpoint IS NOT NULL
               AND NOT EXISTS(SELECT 1 FROM transfer_bindings WHERE info_hash=?1)
               AND NOT EXISTS(SELECT 1 FROM usenet_article_progress WHERE info_hash=?1)",
                params![self.hash, self.generation],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(db_err)?;
        raw.map(|s| serde_json::from_str(&s).map_err(db_err))
            .transpose()
    }
}

// Validate a parked row using the same untouched-file and policy checks as
// admission. Individual file holds live separately on the queue generation.
pub(super) fn parked(mut row: Value, owner: &Owner, category: &Value) -> bool {
    let Some(paused) = row["backup"]["paused"].as_bool() else {
        return false;
    };
    if row["info"]["state"] != "paused"
        || row["info"]["client_state"] != "dupe_backup"
        || !TransferInfo::deserialize(&row["info"]).is_ok_and(|info| owner.owns(&info))
    {
        return false;
    }
    row["backup"] = Value::Null;
    row["info"]["state"] = if paused { "paused" } else { "queued" }.into();
    row["info"]["client_state"] = Value::Null;
    parked_snapshot(row, &owner.hash, category).is_some()
}

impl Database {
    /// Re-enter processing with exactly the saved inputs. Only the operator
    /// fields change. A competing mark, owner or terminal transition wins.
    pub async fn retry_native_usenet_processing(
        &self,
        owner: &UsenetQueueIdentity,
        previous: &TransferInfo,
        mark: Option<UsenetHistoryMark>,
    ) -> Result<bool> {
        let Some(source) = Owner::unbound(owner) else {
            return Ok(false);
        };
        if !source.owns(previous)
            || previous.state != TransferState::Error
            || previous.client_state.as_deref() != Some("failed")
        {
            return Ok(false);
        }
        let category = previous.category.clone();
        let path = previous.save_path.clone();
        let expected = serde_json::to_value(mark).map_err(db_err)?;
        self.with_conn(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(db_err)?;
            let Some(row) = source.load(&tx, false)? else {
                return Ok(false);
            };
            if row["history_mark"] != expected
                || !row["history_hidden_at"].is_null()
                || row["verified_handoff"] == true
                || !row["consumer"].is_null()
                || !row["backup"].is_null()
                || !row["promotion"].is_null()
                || !UsenetDuplicatePolicy::deserialize(&row["duplicate"]).is_ok_and(|p| p.valid())
                || !TransferInfo::deserialize(&row["info"]).is_ok_and(|i| {
                    source.owns(&i) && i.category == category && i.save_path == path
                        && i.state == TransferState::Error && i.client_state.as_deref() == Some("failed")
                })
                || !row["file_states"].as_array().is_some_and(|files| {
                    !files.is_empty() && files.iter().all(|f| f["finalized"] == true && f["digest"].is_string())
                })
            {
                return Ok(false);
            }
            let changed = tx.execute(
                "UPDATE usenet_jobs SET checkpoint=json_set(
                    json_remove(checkpoint,'$.pending_backup','$.history_mark'),
                    '$.info.state','queued','$.info.client_state','recheck','$.info.tracker_status',NULL)
                 WHERE info_hash=?1 AND generation=?2
                   AND EXISTS(SELECT 1 FROM usenet_queue_ids WHERE id=?3 AND paused_files IS NULL)",
                params![source.hash, source.generation, source.id],
            ).map_err(db_err)?;
            if changed != 1 { return Ok(false); }
            tx.commit().map_err(db_err)?;
            Ok(true)
        }).await
    }

    /// Commit the operator's mark and every resulting backup change together.
    /// A stale selection leaves the original mark and any failure intent intact.
    pub async fn mark_native_usenet_history(
        &self,
        owner: &UsenetQueueIdentity,
        info: &TransferInfo,
        (previous, hidden_at): (Option<UsenetHistoryMark>, Option<i64>),
        mark: UsenetHistoryMark,
        promote: Option<(&UsenetQueueIdentity, &Value)>,
        suppress: Vec<(UsenetQueueIdentity, i64)>,
    ) -> Result<bool> {
        use UsenetHistoryMark::{Bad, Good};
        let Some(source) = Owner::unbound(owner) else {
            return Ok(false);
        };
        if !source.owns(info)
            || (promote.is_some() && (mark != Bad || previous == Some(Bad)))
            || (!suppress.is_empty() && mark != Good)
            || !matches!(
                (info.state, info.client_state.as_deref()),
                (TransferState::Completed, Some("verified") | None)
                    | (TransferState::Error, Some("failed"))
                    | (TransferState::Paused, Some("dupe_backup"))
            )
        {
            return Ok(false);
        }
        let category = Value::from(info.category.clone());
        let state = info.state;
        let client = info.client_state.clone();
        let target = if let Some((q, proposed)) = promote {
            let Some(target) = Owner::unbound(q) else {
                return Ok(false);
            };
            if target.hash == source.hash
                || proposed.get("backup").is_some()
                || proposed.get("history_mark").is_some()
                || !proposed["history_hidden_at"].is_null()
                || !TransferInfo::deserialize(&proposed["info"]).is_ok_and(|i| target.owns(&i))
            {
                return Ok(false);
            }
            let Some(expected) = parked_snapshot(proposed.clone(), &target.hash, &category) else {
                return Ok(false);
            };
            Some((
                target,
                expected,
                serde_json::to_string(proposed).map_err(db_err)?,
            ))
        } else {
            None
        };
        let expected_mark = previous
            .map(serde_json::to_value)
            .transpose()
            .map_err(db_err)?;
        let encoded_mark = serde_json::to_string(&mark).map_err(db_err)?;
        self.with_conn(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(db_err)?;
            let Some(mut row) = source.load(&tx, state == TransferState::Completed)? else {
                return Ok(false);
            };
            let Ok(policy) = UsenetDuplicatePolicy::deserialize(&row["duplicate"]) else {
                return Ok(false);
            };
            let changes_backups = target.is_some() || !suppress.is_empty();
            if !policy.valid()
                || (policy.mode == UsenetDuplicateMode::Force && changes_backups)
                || row["generation"].as_u64().is_none_or(|g| g == 0)
                || row["verified_handoff"] == true
                || !row["consumer"].is_null()
                || row["history_hidden_at"] != Value::from(hidden_at)
                || (hidden_at.is_some() && (state != TransferState::Paused || changes_backups))
                || row.get("history_mark") != expected_mark.as_ref()
                || row["info"]["category"] != category
                || !TransferInfo::deserialize(&row["info"])
                    .is_ok_and(|i| source.owns(&i) && i.state == state && i.client_state == client)
            {
                return Ok(false);
            }
            if state == TransferState::Paused {
                // Only the already checked source may carry a previous mark.
                row["history_mark"] = Value::Null;
                row["history_hidden_at"] = Value::Null;
                if !parked(row, &source, &category) {
                    return Ok(false);
                }
            } else if !row["backup"].is_null() {
                return Ok(false);
            }
            let changed = tx
                .execute(
                    "UPDATE usenet_jobs SET checkpoint=json_set(
                    json_remove(checkpoint,'$.pending_backup'),'$.history_mark',json(?3))
                 WHERE info_hash=?1 AND generation=?2",
                    params![source.hash, source.generation, encoded_mark],
                )
                .map_err(db_err)?;
            if changed != 1 {
                return Ok(false);
            }
            if let Some((target, expected, encoded)) = target {
                if target.load(&tx, false)? != Some(expected) {
                    return Ok(false);
                }
                if !replace_checkpoint(&tx, &target.hash, &target.generation, &encoded)? {
                    return Ok(false);
                }
            }
            for (q, at) in suppress {
                let Some(other) = Owner::unbound(&q) else {
                    return Ok(false);
                };
                let Some(row) = other.load(&tx, false)? else {
                    return Ok(false);
                };
                if other.hash == source.hash
                    || row.get("history_mark").is_some()
                    || !row["history_hidden_at"].is_null()
                    || !parked(row, &other, &category)
                {
                    return Ok(false);
                }
                let hidden = tx
                    .execute(
                        "UPDATE usenet_jobs SET checkpoint=json_set(
                        checkpoint,'$.history_hidden_at',?3)
                     WHERE info_hash=?1 AND generation=?2",
                        params![other.hash, other.generation, at],
                    )
                    .map_err(db_err)?;
                if hidden != 1 {
                    return Ok(false);
                }
            }
            tx.commit().map_err(db_err)?;
            Ok(true)
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{UsenetImport, UsenetQueueLookup};
    use chrono::Utc;
    use monarr_core::{
        TransferFile,
        UsenetHistoryMark::{Bad, Good, Success},
    };
    use serde_json::json;
    use std::fs;

    fn job(id: &str, state: TransferState, reason: &str) -> TransferInfo {
        TransferInfo {
            backend: TransferBackendKind::Usenet,
            instance_id: "usenet".into(),
            info_hash: id.into(),
            id: id.into(),
            added_at: Utc::now(),
            category: Some("tv".into()),
            state,
            client_state: Some(reason.into()),
            ..Default::default()
        }
    }

    fn checkpoint(info: &TransferInfo) -> Value {
        json!({
            "info":info, "generation":u64::MAX, "completed_segments":[],
            "duplicate":{"name":"Fixture","key":"series=1","score":4,"mode":"SCORE"},
            "file_states":[{"checks":{},"downloaded_bytes":0,"completed_segments":0,"finalized":false}]
        })
    }

    async fn owner(db: &Database, id: &str) -> Result<UsenetQueueIdentity> {
        Ok(db
            .native_queue_identities(UsenetQueueLookup::UnboundHashes(vec![id.into()]))
            .await?
            .pop()
            .unwrap())
    }

    async fn backup(db: &Database, id: &str) -> Result<(TransferInfo, Value)> {
        let info = job(id, TransferState::Paused, "dupe_backup");
        let mut parked = checkpoint(&info);
        parked["backup"] = json!({"paused":false});
        assert!(db.reserve_usenet_job(&info, &parked).await?);
        let mut proposed = checkpoint(&info);
        proposed["info"]["state"] = json!("queued");
        proposed["info"]["client_state"] = Value::Null;
        Ok((info, proposed))
    }

    #[tokio::test]
    async fn usenet_history_success_preserves_failure_without_creating_proof() -> Result<()> {
        let db = Database::open_in_memory()?;
        let info = job("failed", TransferState::Error, "failed");
        let mut row = checkpoint(&info);
        row["pending_backup"] = json!({"info_hash":"b","generation":"old"});
        assert!(db.reserve_usenet_job(&info, &row).await?);
        let q = owner(&db, &info.id).await?;
        let mut stale = info.clone();
        stale.added_at -= chrono::Duration::seconds(1);
        assert!(
            !db.mark_native_usenet_history(&q, &stale, (None, None), Good, None, vec![])
                .await?
        );
        assert!(
            db.mark_native_usenet_history(&q, &info, (None, None), Success, None, vec![])
                .await?
        );
        assert!(
            !db.mark_native_usenet_history(&q, &info, (None, None), Bad, None, vec![])
                .await?
        );
        row.as_object_mut().unwrap().remove("pending_backup");
        row["history_mark"] = json!("SUCCESS");
        assert_eq!(db.usenet_checkpoints("usenet").await?, vec![row]);
        assert!(matches!(
            db.usenet_import(&info.id).await?,
            UsenetImport::Pending
        ));
        Ok(())
    }

    async fn proof(db: &Database) -> Result<String> {
        db.with_conn(|conn| {
            conn.query_row(
                "SELECT manifest FROM usenet_jobs WHERE info_hash='a'",
                [],
                |row| row.get(0),
            )
            .map_err(db_err)
        })
        .await
    }

    #[tokio::test]
    async fn usenet_history_bad_preserves_proof_and_promotes_once() -> Result<()> {
        let db = Database::open_in_memory()?;
        let temp = tempfile::tempdir()?;
        let mut info = job("a", TransferState::Completed, "verified");
        info.save_path = temp.path().canonicalize()?;
        let path = info.save_path.join("episode.mkv");
        fs::write(&path, b"good")?;
        info.progress = 1.0;
        info.files = vec![TransferFile {
            path: path.clone(),
            progress: 1.0,
            size_bytes: 4,
            ..Default::default()
        }];
        assert!(db.reserve_usenet_job(&info, &checkpoint(&info)).await?);
        let before = proof(&db).await?;
        let q = owner(&db, "a").await?;
        let (_, proposed) = backup(&db, "b").await?;
        let mut target = owner(&db, "b").await?;
        let original = db.usenet_checkpoints("usenet").await?;
        target.id += 1;
        assert!(
            !db.mark_native_usenet_history(
                &q,
                &info,
                (None, None),
                Bad,
                Some((&target, &proposed)),
                vec![]
            )
            .await?
        );
        assert_eq!(db.usenet_checkpoints("usenet").await?, original);
        target.id -= 1;
        assert!(
            db.mark_native_usenet_history(
                &q,
                &info,
                (None, None),
                Bad,
                Some((&target, &proposed)),
                vec![]
            )
            .await?
        );
        let (_, next) = backup(&db, "c").await?;
        let later = owner(&db, "c").await?;
        assert!(
            !db.mark_native_usenet_history(
                &q,
                &info,
                (Some(Bad), None),
                Bad,
                Some((&later, &next)),
                vec![]
            )
            .await?
        );
        let rows = db.usenet_checkpoints("usenet").await?;
        assert_eq!(rows[0]["history_mark"], "BAD");
        assert_eq!(rows[1], proposed);
        assert_eq!(rows[2]["info"]["client_state"], "dupe_backup");
        assert_eq!(proof(&db).await?, before);
        assert!(matches!(
            db.usenet_import("a").await?,
            UsenetImport::Ready(_)
        ));
        fs::write(&path, b"replaced")?;
        assert!(db.usenet_import("a").await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn usenet_history_good_hides_all_selected_backups_or_none() -> Result<()> {
        let db = Database::open_in_memory()?;
        let (info, _) = backup(&db, "a").await?;
        let (sibling, proposed) = backup(&db, "b").await?;
        backup(&db, "c").await?;
        let q = owner(&db, "a").await?;
        let b = owner(&db, "b").await?;
        let c = owner(&db, "c").await?;
        let original = db.usenet_checkpoints("usenet").await?;
        db.with_conn(|conn| conn.execute_batch(
            "INSERT INTO catalog_items(id,kind,title,root_path,created_at,updated_at)
             VALUES('series','series','Fixture','/tv','now','now');
             INSERT INTO transfer_bindings(id,info_hash,catalog_item_id,release_title,created_at,updated_at)
             VALUES('local','c','series','Fixture','now','now');"
        ).map_err(db_err)).await?;
        assert!(
            !db.mark_native_usenet_history(
                &q,
                &info,
                (None, None),
                Good,
                None,
                vec![(b, 123), (c, 123)]
            )
            .await?
        );
        assert_eq!(db.usenet_checkpoints("usenet").await?, original);

        let b = owner(&db, "b").await?;
        assert!(
            db.mark_native_usenet_history(&q, &info, (None, None), Good, None, vec![(b, 123)])
                .await?
        );
        let b = owner(&db, "b").await?;
        assert!(
            !db.mark_native_usenet_history(&b, &sibling, (None, None), Success, None, vec![])
                .await?
        );
        assert!(
            !db.mark_native_usenet_history(
                &q,
                &info,
                (Some(Good), None),
                Bad,
                Some((&b, &proposed)),
                vec![]
            )
            .await?
        );
        assert!(
            db.mark_native_usenet_history(&q, &info, (Some(Good), None), Bad, None, vec![])
                .await?
        );
        assert!(
            db.mark_native_usenet_history(&q, &info, (Some(Bad), None), Success, None, vec![])
                .await?
        );
        let rows = db.usenet_checkpoints("usenet").await?;
        assert_eq!(rows[0]["history_mark"], "SUCCESS");
        assert_eq!(rows[1]["history_hidden_at"], 123);
        assert!(
            db.mark_native_usenet_history(&b, &sibling, (None, Some(123)), Success, None, vec![])
                .await?
        );
        let hidden = db.usenet_checkpoints("usenet").await?;
        assert_eq!(hidden[1]["history_hidden_at"], 123);
        assert_eq!(hidden[1]["history_mark"], "SUCCESS");
        assert_eq!(rows[1]["backup"], original[1]["backup"]);
        assert_eq!(rows[2], original[2]);
        Ok(())
    }
}
