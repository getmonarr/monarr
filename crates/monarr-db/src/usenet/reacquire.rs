//! Explicit redownload keeps the NZBGet group identity. The download,
//! directory, article proofs and file controls belong to a new generation.
use super::{
    db_err,
    history::{parked, Owner},
    Database, UsenetQueueIdentity,
};
use chrono::Utc;
use monarr_core::{Result, TransferInfo, TransferState, UsenetDuplicatePolicy, UsenetHistoryMark};
use rusqlite::{params, TransactionBehavior};
use serde::Deserialize;
use serde_json::Value;

fn ordinary(row: &Value) -> bool {
    row["consumer"].is_null()
        && row["verified_handoff"] != true
        && row["history_hidden_at"].is_null()
        && row["generation"].as_u64().is_some_and(|g| g > 0)
}

fn fresh_files(row: &Value, count: usize) -> bool {
    let (Some(files), Some(inputs)) = (
        row["file_states"].as_array(),
        row["doc"]["files"].as_array(),
    ) else {
        return false;
    };
    count > 0
        && files.len() == count
        && inputs.len() == count
        && files.iter().zip(inputs).all(|(file, input)| {
            let Some(parts) = input["segments"].as_array() else {
                return false;
            };
            !parts.is_empty()
                && file["total_segments"] == parts.len()
                && file["paused"] != true
                && file["downloaded_bytes"] == 0
                && file["completed_segments"] == 0
                && file["sanitized_name"].is_null()
                && file["digest"].is_null()
                && file["expected_crc"].is_null()
                && file["corrupt"] == false
                && file["finalized"] == false
                && file["part_truncated"] == false
                && file["checks"].as_object().is_some_and(|v| v.is_empty())
                && file["written_ranges"]
                    .as_object()
                    .is_some_and(|v| v.is_empty())
        })
}

impl Database {
    /// Retire the exact stored result, including the original output proof.
    /// The caller publishes the fresh record only after this succeeds.
    pub async fn reacquire_native_usenet_job(
        &self,
        owner: &UsenetQueueIdentity,
        previous: &TransferInfo,
        previous_mark: Option<UsenetHistoryMark>,
        next: &TransferInfo,
        checkpoint: &Value,
    ) -> Result<bool> {
        let Some(source) = Owner::unbound(owner) else {
            return Ok(false);
        };
        if !source.owns(previous)
            || !matches!(
                (previous.state, previous.client_state.as_deref()),
                (TransferState::Error, Some("failed"))
                    | (TransferState::Paused, Some("dupe_backup"))
                    | (TransferState::Completed, Some("verified"))
            )
            || next.backend != previous.backend
            || next.instance_id != previous.instance_id
            || next.id != previous.id
            || next.info_hash != previous.info_hash
            || next.category != previous.category
            || next.added_at <= previous.added_at
            || next.save_path == previous.save_path
            || next.save_path.parent() != previous.save_path.parent()
            || next.state != TransferState::Queued
            || next.client_state.is_some()
            || next.completed_at.is_some()
            || next.progress != 0.0
            || next.downloaded_bytes != 0
            || next.download_rate_bps != 0
            || !next.files.is_empty()
            || !ordinary(checkpoint)
            || checkpoint["info"] != serde_json::to_value(next).map_err(db_err)?
            || !UsenetDuplicatePolicy::deserialize(&checkpoint["duplicate"])
                .is_ok_and(|p| p.valid())
            || !checkpoint["history_mark"].is_null()
            || !checkpoint["backup"].is_null()
            || !checkpoint["pending_backup"].is_null()
            || !checkpoint["promotion"].is_null()
            || !checkpoint["schedule"]["resume_at"].is_null()
            || !checkpoint["file_order"].is_null()
            || !checkpoint["completed_segments"]
                .as_array()
                .is_some_and(Vec::is_empty)
            || !fresh_files(checkpoint, owner.file_count)
        {
            return Ok(false);
        }

        let (id, first, count) = (owner.id, owner.first_file_id, owner.file_count);
        let hash = owner.info_hash.clone();
        let generation = owner.generation.clone();
        let replacement = next.added_at.to_rfc3339();
        let previous = previous.clone();
        let expected_mark = serde_json::to_value(previous_mark).map_err(db_err)?;
        let encoded = serde_json::to_string(checkpoint).map_err(db_err)?;
        let doc = checkpoint["doc"].clone();
        let duplicate = checkpoint["duplicate"].clone();
        let path_generation = checkpoint["generation"].clone();
        self.with_conn(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(db_err)?;
            let Some(mut current) = source.load(&tx, previous.state == TransferState::Completed)? else {
                return Ok(false);
            };
            if !ordinary(&current)
                || current["history_mark"] != expected_mark
                || current["generation"] == path_generation
                || current["duplicate"] != duplicate
                || current["doc"] != doc
                || !TransferInfo::deserialize(&current["info"]).is_ok_and(|info| {
                    source.owns(&info)
                        && info.state == previous.state
                        && info.client_state == previous.client_state
                        && info.category == previous.category
                        && info.save_path == previous.save_path
                })
            {
                return Ok(false);
            }
            if previous.state == TransferState::Paused {
                // A mark belongs in the retired snapshot, not the new queue.
                if let Some(mark) = current.as_object_mut().and_then(|v| v.remove("history_mark")) {
                    if UsenetHistoryMark::deserialize(mark).is_err() { return Ok(false); }
                }
                if !parked(current, &source, &Value::from(previous.category)) { return Ok(false); }
            } else if !current["backup"].is_null() {
                return Ok(false);
            }

            let now = Utc::now().to_rfc3339();
            let archived = tx.execute(
                "INSERT INTO usenet_native_revisions(info_hash,generation,queue_id,checkpoint,manifest,retired_at)
                 SELECT j.info_hash,j.generation,q.id,j.checkpoint,j.manifest,?4
                 FROM usenet_jobs j JOIN usenet_queue_ids q USING(info_hash,generation)
                 WHERE j.info_hash=?1 AND j.generation=?2 AND q.id=?3
                   AND q.first_file_id=?5 AND q.file_count=?6
                   AND NOT EXISTS (SELECT 1 FROM usenet_native_revisions
                                   WHERE info_hash=?1 AND generation=?7)",
                params![hash, generation, id, now, first, count, replacement],
            ).map_err(db_err)?;
            if archived != 1 { return Ok(false); }
            let changed = tx.execute(
                "UPDATE usenet_jobs SET generation=?3,checkpoint=?4,manifest=NULL,updated_at=?5
                 WHERE info_hash=?1 AND generation=?2 AND instance_id='usenet' AND removed=0",
                params![hash, generation, replacement, encoded, now],
            ).map_err(db_err)?;
            if changed != 1 { return Ok(false); }
            // Reinsert to run the regular file-ID allocator. Its sequence
            // and the old controls roll back with any failed replacement.
            let removed = tx.execute(
                "DELETE FROM usenet_queue_ids WHERE id=?1 AND info_hash=?2 AND generation=?3",
                params![id, hash, generation],
            ).map_err(db_err)?;
            if removed != 1 { return Ok(false); }
            let inserted = tx.execute(
                "INSERT INTO usenet_queue_ids(id,info_hash,generation) VALUES(?1,?2,?3)",
                params![id, hash, replacement],
            ).map_err(db_err)?;
            let allocated: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM usenet_queue_ids
                 WHERE id=?1 AND info_hash=?2 AND generation=?3
                   AND first_file_id>=?4+?5 AND file_count=?5)",
                params![id, hash, replacement, first, count],
                |row| row.get(0),
            ).map_err(db_err)?;
            if inserted != 1 || !allocated { return Ok(false); }
            tx.commit().map_err(db_err)?;
            Ok(true)
        }).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{UsenetImport, UsenetQueueLookup};
    use monarr_core::{TransferBackendKind, TransferFile};
    use serde_json::json;
    use std::{fs, path::Path};

    fn pair(root: &Path) -> (TransferInfo, TransferInfo) {
        let old = TransferInfo {
            id: "job".into(),
            info_hash: "job".into(),
            backend: TransferBackendKind::Usenet,
            instance_id: "usenet".into(),
            category: Some("tv".into()),
            save_path: root.join("old"),
            total_bytes: 4,
            state: TransferState::Error,
            client_state: Some("failed".into()),
            added_at: Utc::now(),
            ..Default::default()
        };
        let new = TransferInfo {
            state: TransferState::Queued,
            client_state: None,
            added_at: old.added_at + chrono::Duration::seconds(1),
            save_path: root.join("new"),
            ..old.clone()
        };
        (old, new)
    }

    fn snapshot(info: &TransferInfo, generation: u64) -> Value {
        json!({
            "info": info, "generation": generation, "completed_segments": [],
            "duplicate": {"name":"Episode","key":"tv-42","score":4,"mode":"SCORE"},
            "doc": {"total_bytes":4,"files":[{"subject":"Episode","poster":"test",
                "groups":["tv"],"segments":[{"bytes":4,"number":1,"message_id":"article"}]}]},
            "file_states": [{"expected_size":4,"total_segments":1,"downloaded_bytes":0,
                "completed_segments":0,"corrupt":false,"finalized":false,"part_truncated":false,
                "written_ranges":{},"checks":{}}]
        })
    }

    async fn owner(db: &Database) -> Result<UsenetQueueIdentity> {
        Ok(db
            .native_queue_identities(UsenetQueueLookup::UnboundHashes(vec!["job".into()]))
            .await?
            .pop()
            .unwrap())
    }

    #[tokio::test]
    async fn usenet_reacquire_retires_proof_and_rolls_back_failed_reissue() -> Result<()> {
        let db = Database::open_in_memory()?;
        let root = tempfile::tempdir()?;
        let (mut old, next) = pair(root.path());
        fs::create_dir(&old.save_path)?;
        let path = old.save_path.join("episode.mkv");
        fs::write(&path, b"good")?;
        old.state = TransferState::Completed;
        old.client_state = Some("verified".into());
        old.progress = 1.0;
        old.files.push(TransferFile {
            path: path.clone(),
            progress: 1.0,
            size_bytes: 4,
            ..Default::default()
        });
        let mut original = snapshot(&old, 1);
        original["history_mark"] = json!("GOOD");
        assert!(db.reserve_usenet_job(&old, &original).await?);
        let q = owner(&db).await?;
        let fresh = snapshot(&next, u64::MAX);
        assert!(
            !db.reacquire_native_usenet_job(&q, &old, None, &next, &fresh)
                .await?
        );
        let proof: String = db
            .with_conn(|conn| {
                conn.execute_batch(
                    "CREATE TRIGGER deny_reissue BEFORE INSERT ON usenet_queue_ids
                 BEGIN SELECT RAISE(ABORT,'deny reissue'); END;",
                )
                .map_err(db_err)?;
                conn.query_row("SELECT manifest FROM usenet_jobs", [], |r| r.get(0))
                    .map_err(db_err)
            })
            .await?;
        assert!(db
            .reacquire_native_usenet_job(&q, &old, Some(UsenetHistoryMark::Good), &next, &fresh)
            .await
            .is_err());
        assert_eq!(
            db.usenet_checkpoints("usenet").await?,
            vec![original.clone()]
        );
        assert_eq!(owner(&db).await?.marker, q.marker);
        assert!(matches!(
            db.usenet_import("job").await?,
            UsenetImport::Ready(_)
        ));
        db.with_conn(|conn| {
            let count: i64 = conn
                .query_row("SELECT count(*) FROM usenet_native_revisions", [], |r| {
                    r.get(0)
                })
                .map_err(db_err)?;
            assert_eq!(count, 0);
            conn.execute_batch("DROP TRIGGER deny_reissue")
                .map_err(db_err)
        })
        .await?;
        assert!(
            db.reacquire_native_usenet_job(&q, &old, Some(UsenetHistoryMark::Good), &next, &fresh)
                .await?
        );
        assert!(
            !db.reacquire_native_usenet_job(&q, &old, Some(UsenetHistoryMark::Good), &next, &fresh)
                .await?
        );
        assert!(db.save_usenet_job(&old, &original).await.is_err());
        let new = owner(&db).await?;
        assert_eq!(new.id, q.id);
        assert_ne!(new.marker, q.marker);
        assert_eq!(new.generation, next.added_at.to_rfc3339());
        assert_eq!(new.first_file_id, q.first_file_id + 1);
        assert!(db
            .native_queue_identities(UsenetQueueLookup::File(q.first_file_id as i32))
            .await?
            .is_empty());
        assert_eq!(db.usenet_checkpoints("usenet").await?, vec![fresh]);
        assert!(matches!(
            db.usenet_import("job").await?,
            UsenetImport::Pending
        ));
        assert_eq!(fs::read(path)?, b"good");
        db.with_conn(move |conn| {
            let (archived, manifest): (String, String) = conn
                .query_row(
                    "SELECT checkpoint,manifest FROM usenet_native_revisions
                 WHERE info_hash='job' AND queue_id=?1 AND generation=?2",
                    params![q.id, q.generation],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .map_err(db_err)?;
            assert_eq!(archived, original.to_string());
            assert_eq!(manifest, proof);
            Ok(())
        })
        .await
    }

    #[tokio::test]
    async fn usenet_reacquire_rejects_stale_or_bound_jobs() -> Result<()> {
        let db = Database::open_in_memory()?;
        let (old, next) = pair(Path::new("/tv"));
        let original = snapshot(&old, 1);
        let fresh = snapshot(&next, 2);
        assert!(db.reserve_usenet_job(&old, &original).await?);
        let q = owner(&db).await?;
        for (key, bad) in [
            ("generation", json!(1)),
            ("verified_handoff", json!(true)),
            ("history_mark", json!("GOOD")),
            ("completed_segments", json!([[0, 0]])),
            (
                "duplicate",
                json!({"name":"changed","key":"tv-42","score":4,"mode":"SCORE"}),
            ),
        ] {
            let mut changed = fresh.clone();
            changed[key] = bad;
            assert!(
                !db.reacquire_native_usenet_job(&q, &old, None, &next, &changed)
                    .await?,
                "{key}"
            );
        }
        let mut changed = fresh.clone();
        changed["doc"]["files"][0]["segments"][0]["message_id"] = json!("other");
        assert!(
            !db.reacquire_native_usenet_job(&q, &old, None, &next, &changed)
                .await?
        );
        let mut held = original.clone();
        held["info"]["client_state"] = json!("manual_review");
        db.save_usenet_job(&old, &held).await?;
        assert!(
            !db.reacquire_native_usenet_job(&q, &old, None, &next, &fresh)
                .await?
        );
        db.save_usenet_job(&old, &original).await?;
        db.with_conn(|conn| {
            conn.execute_batch(
                "INSERT INTO usenet_article_progress
             SELECT info_hash,generation,path_generation,0,0,0,4,42,NULL FROM usenet_queue_ids;",
            )
            .map_err(db_err)
        })
        .await?;
        assert!(
            !db.reacquire_native_usenet_job(&q, &old, None, &next, &fresh)
                .await?
        );
        db.with_conn(|conn| conn.execute_batch(
            "DELETE FROM usenet_article_progress;
             INSERT INTO catalog_items(id,kind,title,root_path,created_at,updated_at)
             VALUES('series','series','Fixture','/tv','now','now');
             INSERT INTO transfer_bindings(id,info_hash,catalog_item_id,release_title,created_at,updated_at)
             VALUES('local','job','series','Fixture','now','now');"
        ).map_err(db_err)).await?;
        assert!(
            !db.reacquire_native_usenet_job(&q, &old, None, &next, &fresh)
                .await?
        );
        assert_eq!(db.usenet_checkpoints("usenet").await?, vec![original]);
        db.with_conn(|conn| {
            conn.execute_batch("DELETE FROM transfer_bindings")
                .map_err(db_err)
        })
        .await?;
        assert!(
            db.reacquire_native_usenet_job(&q, &old, None, &next, &fresh)
                .await?
        );
        Ok(())
    }

    #[tokio::test]
    async fn usenet_reacquire_backup_resets_file_holds() -> Result<()> {
        let db = Database::open_in_memory()?;
        let (mut old, next) = pair(Path::new("/tv"));
        old.state = TransferState::Paused;
        old.client_state = Some("dupe_backup".into());
        let mut original = snapshot(&old, 1);
        original["backup"] = json!({"paused":true});
        let fresh = snapshot(&next, 2);
        assert!(db.reserve_usenet_job(&old, &original).await?);
        let q = owner(&db).await?;
        db.save_usenet_queue_control(&old, &original, &q, Some(vec![0]))
            .await?;
        assert_eq!(
            db.usenet_checkpoints("usenet").await?[0]["file_states"][0]["paused"],
            true
        );
        assert!(
            db.reacquire_native_usenet_job(&q, &old, None, &next, &fresh)
                .await?
        );
        assert_eq!(db.usenet_checkpoints("usenet").await?, vec![fresh]);
        Ok(())
    }
}
